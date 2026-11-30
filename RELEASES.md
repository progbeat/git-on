# 1.5.5
<!-- Bump: patch -->

- Skip redundant spill verification when preparing a mounted file's first
  content change. Reads of unchanged files continue to verify original data.
- Respect the inherited host disposition of the file-size limit signal.
