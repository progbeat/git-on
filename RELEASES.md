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
- Library callers can retry in the same directory after an SSH connection or
  revision selection failure that shuts down cleanly. Library loads use their
  supplied temporary directory directly, including for index revisions with
  a searchable parent that cannot be listed.
