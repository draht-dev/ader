sed -i 's|return Math.round((cents \* pct) / 100);|return Math.floor((cents * pct) / 100);|' src/money.ts
grep -q 'Math.floor((cents \* pct)' src/money.ts
