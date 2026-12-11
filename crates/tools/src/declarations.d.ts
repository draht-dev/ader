// Host functions as seen by a script: `await tools.fs.read({ path: "a.txt" })`.
// Every function takes one object. A failed call throws an Error. A call that a limit or
// policy refuses throws a Violation (see the type at the end).

declare const tools: {
  fs: {
    /** Whole file as UTF-8 text. Throws Violation (budget.max_file_kb) when it is larger than the per-read limit; then read it in parts. Only regular files can be read. When the file contains a known secret the result is `{ text, redacted: true }` instead of a string: the secret is replaced by "[redacted]", so the text is not the file's bytes. */
    read(args: { path: string }): Promise<string | { text: string; redacted: true }>;
    /** A part of a file: byte offset and length (at least 4), cut at character boundaries. total_bytes is the file size; eof is true when the part reaches its end. offset, bytes, total_bytes and eof always describe file positions. redacted is true when a known secret overlapped the part: every overlapping byte range is replaced by "[redacted]" in text, so text can be shorter or longer than bytes. */
    read(args: { path: string; offset?: number; length?: number }): Promise<{
      text: string;
      offset: number;
      bytes: number;
      total_bytes: number;
      eof: boolean;
      redacted?: true;
    }>;
    /** Creates or replaces a regular file, creating missing directories. Throws Violation (allow.write, protected, budget.max_file_kb). protected also covers files named commondir or gitdir, config files git includes, git hooks directories (also of nested repositories), files named HEAD and directories that contain one (reserved for git). */
    write(args: { path: string; content: string }): Promise<{ bytes: number }>;
    /** Removes a file, a symlink or an empty directory. Throws Violation (allow.write, protected). */
    remove(args: { path: string }): Promise<{ removed: boolean }>;
    /** Moves a regular file, symlink or directory. Throws Violation (allow.write, protected) for either path. */
    rename(args: { from: string; to: string }): Promise<{ renamed: boolean }>;
    /** Entries of a directory (default "."), sorted by path; recursive skips .git and honours .gitignore (a directory whose ignore file is not a regular file is listed but not entered). At most 5000 entries; total is set when more exist. Throws Violation (allow.read). */
    list(args: { path?: string; recursive?: boolean }): Promise<{
      entries: { path: string; type: "file" | "dir"; size: number }[];
      truncated: boolean;
      total?: number;
    }>;
  };
  /** Runs an allowed program without a shell; cmd is a bare name from allow.exec, found on the host's PATH (project-local PATH entries are ignored). Throws Violation (allow.exec, cwd). The run ends at timeout_s or when the script's own time limit is reached, whichever is first: timed_out is then true. A long stdout or stderr is cut: truncated is true, and omitted_bytes and full_output (stderr_omitted_bytes, stderr_full_output) say how much and where the whole text is. full_output is a path relative to the project root: read the rest with tools.fs.read({ path, offset, length }). Output beyond 64 MiB per stream, or beyond 256 MiB of spilled output in the whole task, is not kept: the program is killed, output_cap_hit is true and full_output is missing. */
  exec(args: {
    cmd: string;
    args?: string[];
    cwd?: string;
    stdin?: string;
    timeout_s?: number; // default 120, at most 600
  }): Promise<{
    code: number | null; // null when killed
    stdout: string;
    stderr: string;
    timed_out: boolean;
    truncated: boolean;
    omitted_bytes?: number;
    full_output?: string; // relative to the project root, e.g. ".ader/tmp/run-<id>/out-<id>.txt"
    stderr_omitted_bytes?: number;
    stderr_full_output?: string;
    output_cap_hit?: boolean; // 64 MiB per stream or 256 MiB per task reached; the program was killed
  }>;
};

/** Thrown by a refused host call. */
interface Violation extends Error {
  kind: "budget" | "policy" | "deny";
  rule: string; // e.g. "allow.write", "protected", "budget.max_file_kb"
  limit?: number;
  used?: number;
  hint: string; // what to do instead
}
