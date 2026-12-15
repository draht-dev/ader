import { used, Foo, dup } from "./lib";
import { viaBarrel } from "./named";
export function main(): number {
  return used() + dup() + new Foo().bar() + viaBarrel();
}
