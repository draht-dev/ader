Run JavaScript in a sandbox. `code` is the body of an async function: use `await`, `return` a value. It has no files, network or processes of its own; it reaches the project only through host functions called as `await tools.<name>(args)`. Each takes one object and returns a JSON value. `api()` lists all names. For signatures omitted from the prompt, use `return await api("fs.read", "exec")`, request a namespace with `return await api("fs")`, or search with `return await api({ query: "what you want to do" })`.

Only what the script `return`s or passes to `text(...)` comes back to you. Long output is cut; the result then names a file under `.ader/tmp/` with the whole text, which a later script can read in parts with `tools.fs.read({ path, offset, length })`. `store(key, value)` and `load(key)` keep small JSON values between scripts of this task.

A failed host call throws. A refused call throws a `Violation` with `rule`, `limit`, `used` and `hint`; the hint says what to do instead. An uncaught error ends the script and is reported to you.

An optional first line sets limits for this script: `// @options: {"timeout_ms": 30000, "max_output_tokens": 2000}`
