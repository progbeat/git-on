//! Inflate borrowed HTTP input and process entries off the dispatcher.
use crate::{demand::signal_http2, object::OperationCancelled, pack_stream};
use anyhow::{Context, Result};
use std::{
    os::unix::net::UnixStream,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
    thread::{self, JoinHandle},
};

// Charge waiting entries by their allocated bytes. Complete an entry even
// if it exceeds the budget, then pause before inflating the next one.
const QUEUED_BYTES: usize = 128 * 1024;

pub(super) struct Decoder {
    pack: Option<Box<pack_stream::Response>>,
    pending: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    received: Option<Result<u64>>,
    result: Receiver<Result<pack_stream::Received>>,
    worker: Option<JoinHandle<()>>,
    paused: bool,
    replay: usize,
    wake: Arc<UnixStream>,
}

impl Decoder {
    pub(super) fn new(
        mut pack: pack_stream::Response,
        stop: Arc<AtomicBool>,
        wake: Arc<UnixStream>,
    ) -> Result<Self> {
        let (input, entries) = mpsc::channel::<(pack_stream::PackEntry, bool)>();
        let (complete, result) = mpsc::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let enqueued = pending.clone();
        let mut decoder = pack.defer_entries(Box::new(move |entry, single| {
            let bytes = entry.buffered_bytes();
            enqueued.fetch_add(bytes, Ordering::Relaxed);
            if input.send((entry, single)).is_err() {
                enqueued.fetch_sub(bytes, Ordering::Relaxed);
                return Err(OperationCancelled.into());
            }
            Ok(enqueued.load(Ordering::Acquire) >= QUEUED_BYTES)
        }));
        let unplaced = pending.clone();
        let cancelled = cancel.clone();
        let worker_wake = wake.clone();
        let worker = thread::Builder::new()
            .name("git-on-http-pack".into())
            .spawn(move || {
                let result = (|| {
                    for (entry, single) in entries {
                        if cancelled.load(Ordering::Acquire) || stop.load(Ordering::Relaxed) {
                            return Err(OperationCancelled.into());
                        }
                        let bytes = entry.buffered_bytes();
                        let accepted = decoder.accept(entry, single, None);
                        let previous = unplaced.fetch_sub(bytes, Ordering::AcqRel);
                        if previous >= QUEUED_BYTES && previous - bytes < QUEUED_BYTES {
                            signal_http2(&worker_wake);
                        }
                        accepted?;
                    }
                    if cancelled.load(Ordering::Acquire) {
                        return Err(OperationCancelled.into());
                    }
                    decoder.finish(0)
                })();
                let _ = complete.send(result);
                signal_http2(&worker_wake);
            })
            .context("start Git pack decoder")?;
        Ok(Self {
            pack: Some(Box::new(pack)),
            pending,
            cancel,
            received: None,
            result,
            worker: Some(worker),
            paused: false,
            replay: 0,
            wake,
        })
    }

    fn pause_before_input(&mut self) -> bool {
        self.paused = self.pending.load(Ordering::Acquire) >= QUEUED_BYTES;
        self.paused
    }

    pub(super) fn push(&mut self, bytes: &[u8]) -> Result<bool> {
        if self.pause_before_input() {
            return Ok(false);
        }
        // libcurl redelivers the entire paused buffer. Skip the prefix
        // already parsed, even if it comes back in smaller callbacks.
        let skipped = self.replay.min(bytes.len());
        let consumed = self
            .pack
            .as_mut()
            .unwrap()
            .write_http_chunk(&bytes[skipped..])?;
        if skipped + consumed < bytes.len() {
            self.replay = skipped + consumed;
            self.paused = true;
            // A partial inflate may yield before it has queued any entry.
            // Arrange another dispatcher iteration even without a worker wake.
            if self.pending.load(Ordering::Acquire) < QUEUED_BYTES {
                signal_http2(&self.wake);
            }
            return Ok(false);
        }
        self.replay -= skipped;
        Ok(true)
    }

    pub(super) fn is_paused(&self) -> bool {
        self.paused
    }

    pub(super) fn has_pending_output(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }

    pub(super) fn resume(&mut self) -> bool {
        if !self.paused || self.pause_before_input() {
            return false;
        }
        self.pack.as_mut().unwrap().resume_http_inflate();
        true
    }

    pub(super) fn close(&mut self, success: bool) {
        if !success {
            self.cancel.store(true, Ordering::Release);
        }
        if let Some(pack) = self.pack.take() {
            let received = if success {
                pack.finish_deferred_http()
            } else {
                Err(OperationCancelled.into())
            };
            if received.is_err() {
                self.cancel.store(true, Ordering::Release);
            }
            self.received = Some(received);
        }
    }

    pub(super) fn result(&mut self) -> Option<Result<pack_stream::Received>> {
        match self.result.try_recv() {
            Ok(result) => Some(match (self.received.take(), result) {
                (Some(Err(error)), _) if !crate::object::is_cancelled(&error) => Err(error),
                (_, Err(error)) => Err(error),
                (Some(received), Ok(mut pack)) => received.map(|bytes| {
                    pack.bytes = bytes;
                    pack
                }),
                (None, Ok(_)) => Err(anyhow::anyhow!(
                    "Git pack decoder finished before its response"
                )),
            }),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                Some(Err(anyhow::anyhow!("Git pack decoder exited")))
            }
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.close(false);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
#[test]
fn deferred_delta_reads_the_verified_spilled_base() {
    pack_stream::tests::check_spilled_base(|response, wire| {
        let (_signal, wake) = UnixStream::pair().unwrap();
        let mut decoder = Decoder::new(response, Arc::default(), Arc::new(wake)).unwrap();
        assert!(decoder.push(wire).unwrap());
        decoder.close(true);
        decoder.worker.take().unwrap().join().unwrap();
        decoder.result().unwrap().unwrap()
    });
}

#[cfg(test)]
#[test]
fn a_large_entry_pauses_its_stream_while_publication_waits() {
    use sha1_checked::{Digest, Sha1};
    use std::{io::Write, time::Duration};

    let blob = vec![b'a'; 2 * 1024 * 1024];
    let oid = git2::Oid::hash_object(git2::ObjectType::Blob, &blob).unwrap();
    let mut pack = b"PACK\0\0\0\x02\0\0\0\x02\xb0\x80\x80\x08".to_vec();
    let mut zlib = flate2::write::ZlibEncoder::new(&mut pack, flate2::Compression::fast());
    zlib.write_all(&blob).unwrap();
    zlib.finish().unwrap();
    let boundary = pack.len() - 128;
    // An unrequested base with its own recognizable wire encoding.
    let extra = b"wire";
    let extra_oid = git2::Oid::hash_object(git2::ObjectType::Blob, extra).unwrap();
    pack.push(0x34);
    let encoding = pack.len();
    let mut zlib = flate2::write::ZlibEncoder::new(&mut pack, flate2::Compression::none());
    zlib.write_all(extra).unwrap();
    zlib.finish().unwrap();
    let encoding = encoding..pack.len();
    let checksum = Sha1::digest(&pack);
    pack.extend_from_slice(&checksum);
    let mut wire = format!("000dpackfile\n{:04x}\x01", pack.len() + 5).into_bytes();
    let boundary = wire.len() + boundary;
    let encoding = wire.len() + encoding.start..wire.len() + encoding.end;
    wire.extend(pack);
    wire.extend_from_slice(b"0000");

    let (started, ready) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let response = pack_stream::Response::new(
        vec![oid],
        Box::new(move |_| {
            started.send(())?;
            resume.recv_timeout(Duration::from_secs(5))?;
            Ok(())
        }),
    );
    use std::io::Read;
    let (mut signal, wake) = UnixStream::pair().unwrap();
    signal
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut decoder = Decoder::new(response, Arc::default(), Arc::new(wake)).unwrap();
    assert!(decoder.push(&wire[..boundary]).unwrap());
    let rest = &wire[boundary..];
    assert!(
        !decoder.push(rest).unwrap(),
        "large inflation held the dispatcher"
    );
    assert!(matches!(ready.try_recv(), Err(TryRecvError::Empty)));
    signal.read_exact(&mut [0]).unwrap();
    assert!(decoder.resume());
    let paused = !decoder.push(rest).unwrap();
    let ready = ready.recv_timeout(Duration::from_secs(5));
    let _ = release.send(());
    ready.unwrap();
    assert!(
        paused,
        "another entry could be decoded while publication waits"
    );
    let prefix = decoder.replay;
    assert!(prefix > 0 && prefix < rest.len());
    signal.read_exact(&mut [0]).unwrap();
    assert!(decoder.resume());
    assert!(decoder.push(&rest[..prefix / 2]).unwrap());
    assert!(decoder.push(&rest[prefix / 2..]).unwrap());
    decoder.close(true);
    decoder.worker.take().unwrap().join().unwrap();
    let received = decoder.result().unwrap().unwrap();
    let pack_stream::PackedObject::Blob { zlib, .. } = &received.objects[&extra_oid] else {
        panic!("expected the retained compressed base");
    };
    assert_eq!(&wire[encoding], zlib.as_slice());
}

#[cfg(test)]
#[test]
fn a_failed_decoder_retires_a_paused_http_stream() {
    use super::{Body, Client};
    use curl::multi::Multi;

    let (complete, result) = mpsc::channel();
    let (_signal, wake) = UnixStream::pair().unwrap();
    complete
        .send(Err(std::io::Error::from_raw_os_error(libc::ENOSPC).into()))
        .unwrap();
    let decoder = Decoder {
        pack: None,
        pending: Arc::new(AtomicUsize::new(QUEUED_BYTES)),
        cancel: Arc::default(),
        received: None,
        result,
        worker: None,
        paused: true,
        replay: 0,
        wake: Arc::new(wake),
    };
    let mut client = Client {
        base: "https://example.invalid/".parse().unwrap(),
        ca: None,
        extra_header: None,
        user_agent: None,
        auth: None,
        credential: None,
        multi: Multi::new(),
        active: Default::default(),
        decoding: Default::default(),
        stop: Arc::default(),
    };
    client
        .start_request(7, Vec::new(), Body::Streaming(decoder))
        .unwrap();
    let mut completed = client.poll_active_decoders().unwrap();
    assert!(client.active.is_empty());
    let (token, result) = completed.pop().unwrap();
    assert_eq!(token, 7);
    let error = result.err().unwrap().downcast::<std::io::Error>().unwrap();
    assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
}
