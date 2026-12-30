// Spike 0 runs on Linux. Never unpack downloaded Windows tools in the benchmark.
module.exports = async function extract() {
  throw new Error("Spike 0 disables ZIP extraction. Install rg and fd on PATH.");
};
