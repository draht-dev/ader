sed -i 's|^  return a + b;$|  return Math.abs(a) + Math.abs(b);|' src/money.ts
sed -i 's|addCents(sum, l.unitCents \* l.quantity)|addCents(sum, l.unitCents)|' src/cart.ts
grep -q 'Math.abs(a) + Math.abs(b)' src/money.ts && grep -q 'addCents(sum, l.unitCents)' src/cart.ts
