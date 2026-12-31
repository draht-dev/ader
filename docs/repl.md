# Line mode, AGENTS.md and skills

## The line mode

`ader` without a task, started on a terminal, asks for one prompt after the other:

```
$ ader
ader 0.0.1, anthropic/claude-haiku-5-5, /home/u/project
AGENTS.md is part of the prompt (812 bytes)
/help lists the commands, /model chooses a model, Ctrl+D ends ader
> why does the parser test fail?
```

With [MCP servers](mcp.md) a line such as `MCP servers: docs, files (no sandbox)` names them.

`-C`, `--model`, `--effort`, `--cache-ttl` and `--no-session` work as with `-p`. Whether it starts depends on stdin
alone: if that is no terminal, `ader` without `-p` is a usage error (exit 2), as before. There is no
full-screen interface in v0.1.

The text of the model streams to stdout. Everything else (the prompt, script results, warnings, and
after each prompt a line with turns, tokens and cost) goes to stderr, so `ader > answers.txt` keeps the
answers only. A terminal gets no control sequences from the model, and credentials are masked, as in
the other modes.

### Choosing a model

Run `ader --pick-model` to choose before startup, even if the default provider has no key.
During a session, type `/model`. The menu marks the current choice with ● and lists example
models and [project roles](router.md). “Configured” means the provider has local settings
that pass validation. Browsing never contacts a provider or checks account access.

Enter a number, a role, or any full model ID such as `openai-compat/my-model`.
Type `?sonnet` to filter and `?` to clear the filter. Enter on a blank line or Ctrl+C
cancels the picker (and exits if you opened it at startup).

Each model has a conversation of its own, so prior prompts and script state stay out of the
other models' requests. Switching to a model for the first time starts a fresh one; switching back
goes on where you left it, which also lets the provider read it from its [cache](cache.md). The menu
marks such models as “conversation kept”. If you used another model in between, the next prompt tells
the model that files may have changed. Canceling, selecting the current choice or failing local setup
keeps the existing conversation. The choice lasts for this session. To set a default,
edit `model.use` in your configuration.

### Input

| Input | Effect |
|---|---|
| a line | is sent as a prompt |
| `/model` | opens the model picker |
| `/model provider/id`, `/model role` | switches directly to a model or project role |
| `/new` | starts a fresh conversation with the current model; those of other models stay |
| `/help` | lists these commands |
| `/exit`, `/quit`, Ctrl+D | ends ader with exit code 0 |
| `<<END` | starts a prompt of several lines; a line with only `END` sends it |
| Ctrl+C | stops the running task; on an idle prompt it discards what was typed |

For several lines any word of letters, digits and `_` will do after `<<`. Use it for pasted text too:
without it, every pasted line is a prompt of its own.

```
> <<END
. Rename `load` to `read` in
. - src/a.rs
. - src/b.rs
. END
```

A line that starts with `/` and letters only (`/tmp is full`) is taken for a command, and an unknown one is
not sent. Send such a text as a block. A path like `/etc/hosts` is no command.

Editing is what the terminal itself offers in line mode: Backspace, Ctrl+W (word) and Ctrl+U (line).
There are no arrow keys and no history; `rlwrap ader` adds both. A line with control characters is not
sent. Neither is one of 4095 bytes or more (1023 on macOS), because a terminal silently drops the rest
of a longer line. What you type while a task runs is taken as the next prompt, and so is sent to the model,
unless Ctrl+C discards it.

### Ctrl+C

Ctrl+C ends the running task and nothing else: the model call, the script, and every program the script
started. Then the prompt comes back. Ending programs can take some seconds. Pressing Ctrl+C again does not
end ader in between, so no program is left behind. There is one exception: with `sandbox.backend = "off"`
ader reaches only the process group of the program it started. Everything that leaves this group keeps
running, in every mode: what was started with `setsid`, but also the jobs of a shell with job control
(`set -m`). The same holds for an [MCP server with `sandbox = false`](mcp.md#outside-the-sandbox).

Ctrl+C also works while nobody reads the answer, for example when ader's stdout is a pipe to a program that
has stopped reading. The rest of that answer is then not written. Only the end of a character that is partly
out and a line break still follow, before the next answer or when ader ends, if there is room.

SIGTERM ends the task and then ader (exit 130); a second one ends ader at once. Closing the terminal
(SIGHUP) ends the task and then ader too (exit 129). A repeated SIGHUP changes nothing, because one closed
terminal often sends several.

Programs that scripts start do not have your terminal, in any backend. One that wants a password there, such as
`git` over HTTPS, fails at once, and the model sees its message. With `sandbox.backend = "off"` there is one way
around this: a program that is told the name of the terminal's device, such as the passphrase prompt of `gpg`
through `GPG_TTY`, can still ask there. An answer typed after its timeout is taken as the next prompt; unset
`GPG_TTY` before you start ader to rule that out.

### One conversation

The prompts of a session to one model share one conversation. Each request holds the same prefix and all earlier
messages unchanged, so the provider's prompt cache keeps working from prompt to prompt. Values that
scripts keep with `store()` stay until `/new`.

With a role (`--model implement`) every prompt starts at the first model of its chain again, unless that model
cannot continue the conversation: [router.md](router.md).

Budgets count per prompt, as if each were an `ader -p` run. A long conversation is sent again
with every request and counts against `budget.tokens` each time, also when it comes from the cache: when
prompts start to run out of budget, use `/new`.

A task that fails or runs out of budget does not end the session:

- After a cancel the model is told that the task was cancelled. Calls that did not run get a result saying so.
- A prompt that failed without any answer (the provider refused it, say) is taken out of the conversation
  again, and ader says so. Send it again to retry.
- An answer that was cut off or refused stays in the conversation as its text only.
- If the provider refuses every further request (the conversation has become too long for the model),
  `/new` is the way out. ader does not shorten a conversation by itself.

### Session logs

Each prompt has a session log of its own, as each `-p` run has. ader names the file of the first one after its
answer; the later ones are next to it, in `.ader/sessions/`. If the conversation already has messages when
the prompt starts, the second line of the log is
`{"type": "continues", "messages": <n>, "session": "<file>"}`: the conversation so far had `n` messages, and
`file` is the log of the prompt before (`null` if it has none). The line is missing while the conversation is
empty: for the first prompt, after `/new`, and also for the next prompt when the first one failed and was
taken out of the conversation. A first prompt that you cancelled stays in it, even without an answer, so the
next one has the line. The results and the note that ader adds after a cancel are not in the logs.

## AGENTS.md

`AGENTS.md` in the project root is part of the prompt, in every mode (`-p`, json, rpc and the line mode).
It is appended to the config part of the prefix, whole, with credentials masked. Without the file the
prefix is byte for byte what it was.

- ader reads it once, when it starts. A change during a session (by you or by a script) counts from the
  next start on, so the prefix stays the same for the whole session.
- It may have at most 64 KiB (about 16,000 tokens, sent with every request).
- It must be a regular file in UTF-8. A link is followed if it stays inside the project.
- A file that breaks one of these rules is an error, and ader does not start (exit 1). It is never cut or
  ignored: it may say what must not be done here.
- A blank file counts as none. A byte order mark at its start is not sent.

Only this one file is read: no `CLAUDE.md`, no `AGENTS.override.md`, none in directories above or below the
project root, no global one.

## Skills

A skill is a directory with a `SKILL.md`, as in [draht](https://github.com/draht-dev/draht) and the
[Agent Skills specification](https://agentskills.io/specification):

```markdown
---
name: release
description: How to cut a release of this project. Use when asked to publish a version.
---

# Release

1. Run `scripts/check.sh` ...
```

ader searches `.draht/skills/` and `.agents/skills/` in the project root, including subdirectories. The prompt
lists the name, description and file of each skill, sorted by name. The text is not in the prompt: when a
task matches, the model reads the file with `tools.fs.read`, like any other file of the project.

- `description` is required, at most 1024 characters. `name` is lowercase letters, digits and single
  hyphens, at most 64; without it the directory's name counts. A skill with
  `disable-model-invocation: true` is not listed. Other fields, `allowed-tools` among them, have no effect.
- A skill that breaks these rules is left out, with a notice on stderr. So is one that scripts may not read
  (`allow.read`), and the second of two with the same name.
- Links that lead out of the project are not followed (with a notice). Links inside it are.
- The list may have at most 32 KiB. Skills that do not fit are left out from the end of the sorted list, and
  the prompt says how many.
- stderr shows the first 20 notices about skills and then only how many more there are. So it does not name
  every skill that is left out when there are more.
- The search goes 8 directories deep, looks at 10,000 directory entries at most, and says when it stops there.
  Directories that start with a dot and `node_modules` are skipped.

The frontmatter is read by a small parser: plain, quoted and block text (`|`, `>`) at the top level.
A plain value with `: ` in it is refused, as in YAML; put it in quotes.

Differences from draht: single Markdown files are not skills, `.gitignore` is not looked at, there is no
`/skill:name` command, and no user-level skills are read.

## What project text can do

`AGENTS.md` and skills come with the project, so they are as trustworthy as the project. They are text
for the model and nothing else: ader reads no setting from them, and allowlists, budgets and the sandbox
hold whatever they say. They can still tell the model to do harmful things within those limits, so
look at them, and at `ader.toml`, before you run ader in a project you do not know. A script that may write
in the project may also change them, for later sessions.

## Known limits

- Output files under `.ader/tmp/` are deleted when their prompt ends. A later prompt of the conversation that
  wants to read one gets an error and has to run the script again.
- A paste without `<<END` is one prompt per line.
- With `ader 2>&1 | program`, a program that stops reading makes ader wait at its next message on stderr:
  Ctrl+C has no effect until it reads again, and only a second SIGTERM ends ader.
