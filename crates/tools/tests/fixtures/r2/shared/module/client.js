const make = require("./bench.worker")
function go() {
  return make()
}
module.exports = go
