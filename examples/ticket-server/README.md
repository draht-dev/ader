# Join an MCP server with the code

`server/main.mjs` is a small MCP server for 70 tickets, 20 per page. Some `TODO(#…)` comments in `src` belong to tickets
that are closed by now. In a script the server is a function like any other, so paging through it and searching the code
fit into one script.

```sh
ader trust   # the server needs node
ader -p "Remove the TODO comments whose ticket is closed, and list the ones that are still open with the title of the ticket."
```

**What you should get:** four comments gone, four left with their titles. The 70 tickets never reach the model.

**Permissions:** writes `src`, runs `node`, which the server needs. The server runs in the sandbox.

A script for it can look like this:

```js
const tickets = new Map();
for (let page = 1; page; ) {
  const { structured } = await tools.tickets.list_tickets({ page });
  for (const ticket of structured.tickets) tickets.set(ticket.id, ticket);
  page = structured.next;
}
const { entries } = await tools.fs.list({ path: "src" });
const open = [], removed = [];
for (const { path } of entries) {
  const before = await tools.fs.read({ path });
  const after = before.replace(/^ *\/\/ TODO\(#(\d+)\).*\n/gm, (line, id) => {
    const ticket = tickets.get(Number(id));
    if (ticket?.state !== "closed") { open.push(`${path}: #${id} ${ticket?.title}`); return line; }
    removed.push(`${path}: #${id}`);
    return "";
  });
  if (after !== before) await tools.fs.write({ path, content: after });
}
return { removed, open };
```
