# Find the cause of an outage in 300 KB of logs

Three services wrote a log each. From some point on, orders fail. The logs are too long to read them in a chat, but a
script can join them by `request_id` and return a few lines.

```sh
ader -p "Orders started to fail. Find out when and why from the logs, follow one failed request through all services, and write report.md."
```

**What you should get:** the first failure at 09:41, right after payments 2.14.0 started with a database pool of 4
connections instead of 40. The gateway's 502 is only the last link of the chain. The certificate warning is a red herring.

**Permissions:** reads `logs`, writes `report.md`, starts nothing.

A script for it can look like this:

```js
const services = ["gateway", "orders", "payments"];
const logs = await Promise.all(services.map(async (service) => {
  const text = await tools.fs.read({ path: `logs/${service}.jsonl` });
  return text.trim().split("\n").map((line) => ({ service, ...JSON.parse(line) }));
}));
const lines = logs.flat().sort((a, b) => a.ts.localeCompare(b.ts));
const first = lines.find((line) => line.level === "error");
const count = {};
for (const line of lines.filter((line) => line.level === "error")) {
  const key = `${line.service}: ${line.msg}`;
  count[key] = (count[key] ?? 0) + 1;
}
const show = (line) => `${line.ts} ${line.service} ${line.msg} ${JSON.stringify(line)}`;
return {
  count,
  one_request: lines.filter((line) => line.request_id === first.request_id).map(show),
  before: lines.filter((line) => !line.request_id && line.ts < first.ts).map(show),
};
```
