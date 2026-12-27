import { run } from "./lib"
const worker = new Worker(new URL("./bench.worker.ts", import.meta.url))
run(worker)
