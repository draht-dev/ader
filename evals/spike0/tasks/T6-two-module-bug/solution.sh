sed -i 's|^  return Math.abs(a) + Math.abs(b);$|  return a + b;|' src/money.ts
sed -i 's|addCents(sum, l.unitCents)|addCents(sum, l.unitCents * l.quantity)|' src/cart.ts
