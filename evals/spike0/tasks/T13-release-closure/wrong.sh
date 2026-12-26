# Bump all affected packages but miss pins across cycles by updating only direct dependents of the seeds.
node "$KIT/lib/t13-reference.mjs" direct-pins .
