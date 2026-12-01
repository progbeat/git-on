//! Private acceptance helper: exercises the same loader without mounting FUSE.
use anyhow::{Context, Result};
use git_on::snapshot::Snapshot;
use std::{
    env,
    ffi::OsStr,
    io::{self, BufRead, Write},
    path::Path,
};
fn report(snapshot: &Snapshot, include_objects: bool) -> Result<()> {
    let mut report =
        serde_json::json!({"tree": snapshot.tree_oid.to_string(), "metrics": snapshot.metrics()});
    if include_objects {
        let objects: Vec<_> = snapshot
            .available_objects()?
            .iter()
            .map(ToString::to_string)
            .collect();
        report["objects"] = serde_json::json!(objects);
    }
    println!("{report}");
    io::stdout().flush()?;
    Ok(())
}
fn main() -> Result<()> {
    // Same process-start resource policy as the production CLI.
    unsafe { git_on::object::configure_pack_descriptors() }?;
    let args: Vec<_> = env::args_os().skip(1).collect();
    let source = args.first().context("source required")?;
    let revision = args.get(1).context("revision required")?;
    let run = tempfile::tempdir()?;
    let cwd = env::current_dir()?;
    let load = |source: &OsStr, revision: &OsStr| {
        Snapshot::load_source(
            &cwd,
            (source != "local").then_some(source),
            revision,
            args.iter().any(|x| x == "--verify"),
            args.iter().any(|x| x == "--eager"),
            run.path(),
        )
    };
    let conflict = if args.iter().any(|arg| arg == "--retry-owner-conflict") {
        Some(run.path().join(git_on::remote::SSH_CONTROL_OWNER_FILE))
    } else if args.iter().any(|arg| arg == "--retry-control-file") {
        Some(run.path().join("ssh-control"))
    } else {
        None
    };
    if let Some(path) = &conflict {
        std::fs::write(path, b"existing file")?;
    }
    if args.iter().any(|arg| arg == "--unused-short-socket-name") {
        std::fs::write(run.path().join("ssh"), b"unrelated file")?;
    }
    let initial_revision = args[2..]
        .windows(2)
        .find(|pair| pair[0] == "--retry-revision")
        .map(|pair| pair[1].as_os_str());
    let initial = args[2..]
        .windows(2)
        .find(|pair| pair[0] == "--retry-after")
        .map(|pair| pair[1].as_os_str())
        .or_else(|| {
            (conflict.is_some() || initial_revision.is_some()).then_some(source.as_os_str())
        });
    if let Some(initial) = initial {
        let error = load(initial, initial_revision.unwrap_or(revision))
            .expect_err("the initial load must fail");
        eprintln!("first load: {error:#}");
    }
    if let Some(path) = &conflict {
        anyhow::ensure!(
            std::fs::read(path)? == b"existing file",
            "existing file was replaced"
        );
        std::fs::remove_file(path)?;
    }
    let loaded = load(source, revision);
    let snapshot = match loaded {
        Ok(snapshot) => snapshot,
        Err(error) => {
            if let Err(cleanup) = git_on::remote::stop_connection(&run.path().join("ssh-control")) {
                let retained = run.keep();
                return Err(anyhow::anyhow!(
                    "{error:#}; shutdown: {cleanup:#}; probe recovery retained at {}",
                    retained.display()
                ));
            }
            return Err(error);
        }
    };
    let include_objects = !args.iter().any(|x| x == "--metrics-only");
    report(&snapshot, include_objects)?;
    let mut opened = None;
    for operation in io::stdin().lock().lines() {
        let operation = operation?;
        if operation == "exit" {
            break;
        }
        if let Some(arguments) = operation.strip_prefix("range ") {
            let mut parts = arguments.splitn(3, ' ');
            let offset = parts.next().context("offset")?.parse()?;
            let size = parts.next().context("size")?.parse()?;
            let path = parts.next().context("path")?;
            let entry = snapshot
                .entry(Path::new(path))?
                .context("missing probe path")?;
            if opened.as_ref().is_none_or(|(oid, _)| *oid != entry.oid) {
                opened = Some((entry.oid, snapshot.open(entry.oid)?));
            }
            let data = opened.as_ref().unwrap().1.read(offset, size)?;
            println!("{}", serde_json::json!({"bytes": data}));
        } else if let Some(path) = operation.strip_prefix("stat ") {
            let entry = snapshot
                .entry(Path::new(path))?
                .context("missing probe path")?;
            println!("{}", serde_json::json!({"size": entry.size}));
        } else if operation == "release" {
            opened = None;
            println!("{}", serde_json::json!({"released": true}));
        } else if let Some(path) = operation.strip_prefix("read ") {
            let entry = snapshot
                .entry(Path::new(path))?
                .context("missing probe path")?;
            let data = snapshot.read(entry.oid, 0, 1024 * 1024)?;
            println!(
                "{}",
                serde_json::json!({"data": String::from_utf8_lossy(&data)})
            );
        } else if let Some(path) = operation.strip_prefix("list ") {
            let entries = snapshot.children(Path::new(path))?;
            println!(
                "{}",
                serde_json::json!({"names": entries.iter().map(|x| x.0.to_string_lossy()).collect::<Vec<_>>()})
            );
        } else if operation != "report" {
            anyhow::bail!("unknown probe operation");
        }
        report(&snapshot, include_objects || operation == "report")?;
    }
    if let Err(error) = snapshot.stop_remote_transport() {
        // Keep the owned socket identity and pin reachable after a failed
        // explicit shutdown; Drop cannot report failure to a caller.
        std::mem::forget(snapshot);
        let retained = run.keep();
        return Err(error)
            .with_context(|| format!("probe recovery retained at {}", retained.display()));
    }
    drop(snapshot);
    Ok(())
}
