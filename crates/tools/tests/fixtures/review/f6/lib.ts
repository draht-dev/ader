export default function dflt() { return 1 }
export function named() { return 2 }
function priv() { return 3 }
export const keep = priv
