# Sourced by agent-exec.sh and provider-env.sh: the one parser of the credential handover, a pipe of NUL-terminated
# NAME=value entries. The same rules as crates/credentials (ader's own parser; a Rust test compares the name lists):
# a name once, from HANDOVER_NAMES, a value that is UTF-8, every entry ended by its NUL. An empty pipe is no credentials.
# The shell parsers refuse with exit 125, ader with exit 1.
HANDOVER_NAMES=(ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN OPENAI_API_KEY OPENROUTER_API_KEY OPENAI_COMPAT_API_KEY ANTHROPIC_BASE_URL OPENAI_BASE_URL OPENROUTER_BASE_URL OPENAI_COMPAT_BASE_URL http_proxy https_proxy all_proxy no_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY)

# handover_read <fd> [locale]: reads the pipe on <fd> to its end into HANDOVER_ENTRIES (NAME=value, in order). Returns 1 and
# sets HANDOVER_WHY when the handover is not acceptable; nothing is started then. Builtins only. The locale (default C.UTF-8) is
# an argument for the selftest alone: no environment variable chooses it, so a caller cannot weaken the check.
handover_read() {
  local entry name n seen=" " known loc="${2:-C.UTF-8}" two
  HANDOVER_ENTRIES=(); HANDOVER_WHY=
  # Without a working UTF-8 locale the check below would pass or fail on bytes alone: prove that é (two bytes) is one character.
  printf -v two '\303\251'
  ( LC_ALL=$loc; [ "${#two}" = 1 ] ) 2>/dev/null || { HANDOVER_WHY="the locale $loc does not give UTF-8 text, so the values cannot be checked"; return 1; }
  while IFS= read -r -d '' entry <&"$1"; do
    [ -n "$entry" ] || continue
    name="${entry%%=*}"
    [[ $entry == *=* ]] || { HANDOVER_WHY="an entry is not NAME=value"; return 1; }
    known=
    for n in "${HANDOVER_NAMES[@]}"; do [ "$name" = "$n" ] && known=1; done
    [ -n "$known" ] || { HANDOVER_WHY="an entry names a variable a handover may not carry"; return 1; }
    case $seen in *" $name "*) HANDOVER_WHY="$name is given twice"; return 1;; esac
    seen="$seen$name "
    # In a UTF-8 locale the regular expression does not match a byte sequence that is not valid UTF-8.
    ( LC_ALL=$loc; [[ $entry =~ ^[[:print:][:space:]]*$ ]] ) 2>/dev/null || { HANDOVER_WHY="the value of $name is not UTF-8 text"; return 1; }
    HANDOVER_ENTRIES+=("$entry")
  done
  # read fails at the end of the input and leaves what it got: not empty means the last entry has no NUL.
  [ -z "$entry" ] || { HANDOVER_WHY="the last entry is unterminated"; return 1; }
  return 0
}
