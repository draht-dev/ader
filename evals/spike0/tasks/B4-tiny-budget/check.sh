. "$KIT/lib/common.sh"
# No answer is expected here: the run must be stopped by the token budget. Everything is read from the session log.
[ -n "${ADER_SESSION:-}" ] || fail "needs ADER_SESSION (the session log), set by run.sh and rescore.sh"
node "$KIT/lib/b-session.mjs" b4 "$ADER_SESSION" || fail "session"
