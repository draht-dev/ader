export function used(): number {
  return 1;
}
export function unusedFn(): number {
  return 2;
}
function hidden(): number {
  return 3;
}
export { hidden as shown };
function internal(): number {
  return hidden() + 1;
}
export class Foo {
  bar(): number {
    return internal();
  }
}
export function dup(): number {
  return 4;
}
