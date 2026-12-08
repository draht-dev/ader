for f in $(grep -l 'oldLog' src/*.ts | grep -v legacy.ts); do
  sed -i 's|import { oldLog } from "./legacy";|import { logger } from "./logger";|; s/\boldLog(/logger.info(/g' "$f"
done
rm src/legacy.ts
