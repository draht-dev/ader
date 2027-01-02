// A small MCP server without dependencies: one JSON message per line on stdin and stdout.
import { readFileSync } from "node:fs";
import { createInterface } from "node:readline";

const tickets = JSON.parse(readFileSync(new URL("./tickets.json", import.meta.url), "utf8"));
const PAGE = 20;

const tools = [
  {
    name: "list_tickets",
    description: "One page of 20 tickets, oldest first. `next` is the number of the next page, or null.",
    inputSchema: { type: "object", properties: { page: { type: "integer", minimum: 1 } } },
    outputSchema: {
      type: "object",
      properties: {
        tickets: {
          type: "array",
          items: {
            type: "object",
            properties: { id: { type: "integer" }, title: { type: "string" }, state: { enum: ["open", "closed"] } },
            required: ["id", "title", "state"],
          },
        },
        next: { type: ["integer", "null"] },
      },
      required: ["tickets", "next"],
    },
  },
];

function list({ page = 1 }) {
  const from = (page - 1) * PAGE;
  const next = from + PAGE < tickets.length ? page + 1 : null;
  return { tickets: tickets.slice(from, from + PAGE), next };
}

function answer({ method, params }) {
  switch (method) {
    case "initialize":
      return {
        protocolVersion: params.protocolVersion,
        capabilities: { tools: {} },
        serverInfo: { name: "tickets", version: "1.0.0" },
      };
    case "tools/list":
      return { tools };
    case "tools/call": {
      const result = list(params.arguments ?? {});
      return { content: [{ type: "text", text: JSON.stringify(result) }], structuredContent: result };
    }
  }
}

createInterface({ input: process.stdin }).on("line", (line) => {
  const message = JSON.parse(line);
  if (message.id === undefined) return;
  const result = answer(message);
  const error = { code: -32601, message: `unknown method ${message.method}` };
  console.log(JSON.stringify({ jsonrpc: "2.0", id: message.id, ...(result ? { result } : { error }) }));
});
