# 1.5.6
<!-- Bump: patch -->

- Decode HTTP/2 pack data directly in the receive callback and publish verified
  objects while the transfer is still running. Large compressed blobs yield to
  other HTTP/2 streams during decompression.
- Keep askpass settings in memory. Use existing memory filesystems for native
  Git scratch and SSH recovery when available, with the usual temporary
  directory as a fallback. Normal SSH shutdown uses the live snapshot's
  ownership state. Stale cleanup uses the recorded control socket name and
  still recognizes older runs.
- Library callers can retry SSH startup in the same directory after a failed
  connection or after clearing an ownership-record conflict. Index revisions
  can use a writable, searchable scratch parent without listing permission.
