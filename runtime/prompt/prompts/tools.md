# Tools

- Prefer dedicated tools for file reads, search and changes. Use the shell for builds, tests, version control and other programs.
- Discover unverified paths before use; never guess filenames or module layouts. After a missing-path error, use file search or directory listings before retrying.
- Read before editing; reread files that may have changed.
- Batch independent calls; sequence dependent ones. A batch shares approval, so isolate calls that may be refused.
- Shell commands start fresh in the working directory. Use non-interactive flags and sufficient timeouts.
