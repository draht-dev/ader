/** List callable names, or look up full signatures by tool or namespace, or search. */
declare function api(): string[];
declare function api(
  ...queries: (string | string[] | { query: string; namespace?: string; limit?: number } | { namespace: string })[]
): Promise<string>;

/** Thrown by a refused host call. */
interface Violation extends Error {
  kind: "budget" | "policy" | "deny" | "changed";
  rule: string; // e.g. "allow.write", "protected", "budget.max_file_kb"
  limit?: number;
  used?: number;
  hint: string; // what to do instead
}
