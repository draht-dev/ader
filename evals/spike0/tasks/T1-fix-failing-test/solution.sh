sed -i 's|return Math.floor((cents \* pct) / 100);|return Math.round((cents * pct) / 100);|' src/money.ts
