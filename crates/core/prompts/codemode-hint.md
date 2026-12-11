
How to use it well:
- Do parsing, filtering, sorting, counting and math in the script itself. Do not shell out to `node -e`, `python`, `jq` or heredocs through `tools.exec`.
- Use `tools.exec` only for the project's own programs (tests, build, git, rg).
- Prefer one larger script that loops over many files to many small calls.
- Delete scratch files before you finish.
