# Turn messy exports into a report

Three months of orders from two shop systems: one month has other column names, other dates and amounts like `1.234,50`.
Some orders appear twice, some customers do not exist, refunds are in a file of their own and amounts in three currencies.

```sh
ader -p "Write out/report.md: revenue in EUR by month and by country after refunds. List what was wrong with the data. Count every order once."
```

**What you should get:** two tables whose totals agree, and a list with the duplicates and the orders of the unknown
customer `C9999`. The numbers come from code, not from the model's head.

**Permissions:** reads `data`, writes `out`, starts nothing.

A script for it can look like this:

```js
const read = (name) => tools.fs.read({ path: `data/${name}` });
const rows = (text, sep) => text.trim().split("\n").slice(1).map((line) => line.split(sep));
const countries = new Map(rows(await read("customers.csv"), ",").map(([id, , country]) => [id, country]));
const rates = JSON.parse(await read("rates.json")).per_euro;
const refunds = new Map(JSON.parse(await read("refunds.json")).map((refund) => [refund.order, refund.amount]));

const orders = new Map(), twice = [], unknown = [];
for (const month of ["10", "11", "12"]) {
  const text = await read(`orders-2026-${month}.csv`);
  const german = text.startsWith("order;");
  for (const [id, , customer, raw, currency] of rows(text, german ? ";" : ",")) {
    if (orders.has(id)) { twice.push(id); continue; }
    if (!countries.has(customer)) unknown.push(id);
    const amount = Number(german ? raw.replaceAll(".", "").replace(",", ".") : raw);
    const refund = refunds.get(id) ?? 0;
    const euro = (amount - (refund === "full" ? amount : refund)) / rates[currency];
    orders.set(id, { month: `2026-${month}`, country: countries.get(customer) ?? "unknown", euro });
  }
}
const table = (key) => {
  const sums = {};
  for (const order of orders.values()) sums[order[key]] = (sums[order[key]] ?? 0) + order.euro;
  const lines = Object.entries(sums).sort().map(([name, sum]) => `| ${name} | ${sum.toFixed(2)} |`);
  return `| ${key} | EUR |\n|---|---|\n${lines.join("\n")}\n`;
};
const problems = `- twice: ${twice.join(", ")}\n- unknown customer: ${unknown.join(", ")}\n`;
await tools.fs.write({
  path: "out/report.md",
  content: `# Revenue after refunds\n\n${table("month")}\n${table("country")}\n## Problems in the data\n\n${problems}`,
});
return { orders: orders.size, twice: twice.length, unknown: unknown.length };
```
