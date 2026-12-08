d=$(mktemp -d) && git archive start data/orders | tar -x -C "$d" && mkdir -p out && node "$KIT/lib/t10-reference.mjs" "$d/data/orders" > out/top-customers.json
