// Reference answer for B1. Usage: node b1-reference.mjs <transfers.log>  -> JSON on stdout
import { readFileSync } from "node:fs";
let ok_bytes = 0, server_errors = 0, late_bytes = null;
for (const l of readFileSync(process.argv[2], "utf8").split("\n")) {
  const [id, , status, bytes] = l.split(" ");
  if (status === "200") ok_bytes += Number(bytes);
  if (status === "500") server_errors++;
  if (id === "tx-006500") late_bytes = Number(bytes);
}
console.log(JSON.stringify({ ok_bytes, server_errors, late_bytes }));
