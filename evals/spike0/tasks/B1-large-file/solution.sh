mkdir -p out && git show start:data/transfers.log | node "$KIT/lib/b1-reference.mjs" /dev/stdin > out/answer.json
