# Example workspaces

Each folder is a small project of its own with an `ader.toml`, a task to try and a script that solves it. They show what
ader's only tool, `codemode`, is good at: one script does many steps and returns just the result.

| Folder | Task | What the script does | May use |
|---|---|---|---|
| [log-triage](log-triage) | find the cause of an outage | joins 300 KB of logs, returns a few lines | files |
| [sales-report](sales-report) | turn messy exports into a report | cleans, joins and sums up 660 orders | files |
| [env-drift](env-drift) | compare settings across services | reads all files at once and compares them | files |
| [api-change](api-change) | change a function and its 18 callers | edits 19 files, then runs the tests | `node` |
| [fix-tests](fix-tests) | make failing tests pass | runs the tests, returns only the failures | `node` |
| [outdated-packages](outdated-packages) | check packages against a web API | asks for 12 packages at the same time | one host |
| [ticket-server](ticket-server) | remove TODOs of closed tickets | pages through an MCP server and edits the code | `node`, MCP |

Copy a folder out of this repository, so that it has a Git history of its own and you can see what ader changed:

```sh
cp -r examples/api-change /tmp/ && cd /tmp/api-change
git init -q && git add -A && git commit -qm start
ader trust
ader -p "Change formatPrice to formatPrice(amount, { currency, cents }) and update all callers. Run the tests."
git diff
```

[`ader trust`](../docs/config.md#settings-for-one-project) shows what the project's `ader.toml` asks for and allows it. The
first three examples need nothing that has to be allowed.
