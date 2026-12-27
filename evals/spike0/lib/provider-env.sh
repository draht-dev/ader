# Sourced by run.sh and gate.sh: which environment an ader model string needs. ader reads keys and base URLs from the
# environment only (never from ader.toml), so the kit checks the same variables before it starts a long run.
#   anthropic/<id>                  ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN, ANTHROPIC_BASE_URL optional
#   openai/<id>                     OPENAI_API_KEY (optional when OPENAI_BASE_URL is set), OPENAI_BASE_URL optional
#   openrouter/<vendor>/<id>        OPENROUTER_API_KEY, OPENROUTER_BASE_URL optional
#   openai-compat/<id>              OPENAI_COMPAT_BASE_URL (llama.cpp, vLLM, Ollama /v1), OPENAI_COMPAT_API_KEY optional

. "${BASH_SOURCE[0]%/*}/handover.sh"   # the one parser of the credential handover (HANDOVER_NAMES, handover_read)

# Model argument (<model>[:level]) without the level. A trailing :low..max, :off or :minimal is the thinking level;
# any other colon belongs to the model id (OpenRouter has ids such as vendor/model:free).
model_without_level() {
  case "${1##*:}" in
    off|minimal|low|medium|high|xhigh|max) [ "$1" != "${1##*:}" ] && { echo "${1%:*}"; return; };;
  esac
  echo "$1"
}
provider_of() { local m; m="$(model_without_level "$1")"; echo "${m%%/*}"; }

# Prints one line saying what is missing and returns 1, or returns 0.
provider_env_check() {
  case "$(provider_of "$1")" in
    anthropic) [ -n "${ANTHROPIC_API_KEY:-}${ANTHROPIC_AUTH_TOKEN:-}" ] || { echo "set ANTHROPIC_API_KEY (or ANTHROPIC_AUTH_TOKEN) for the ader modes"; return 1; };;
    openai) [ -n "${OPENAI_API_KEY:-}${OPENAI_BASE_URL:-}" ] || { echo "set OPENAI_API_KEY (or OPENAI_BASE_URL for a server without a key) for the ader modes"; return 1; };;
    openrouter) [ -n "${OPENROUTER_API_KEY:-}" ] || { echo "set OPENROUTER_API_KEY for the ader modes"; return 1; };;
    openai-compat) [ -n "${OPENAI_COMPAT_BASE_URL:-}" ] || { echo "set OPENAI_COMPAT_BASE_URL (and OPENAI_COMPAT_API_KEY if the server wants one) for the ader modes"; return 1; };;
    *) echo "unknown provider in '$1': use anthropic/, openai/, openrouter/<vendor>/ or openai-compat/"; return 1;;
  esac
}

# Points the model's provider at a mock: $1 model, $2 base URL of the mock's host (http://127.0.0.1:<port>). Exports a
# dummy key ($MOCK_KEY, default sk-dummy-mock). Used by the dry modes only; nothing can reach a real API.
provider_env_mock() {
  case "$(provider_of "$1")" in
    anthropic) export ANTHROPIC_BASE_URL="$2" ANTHROPIC_API_KEY=${MOCK_KEY:-sk-dummy-mock};;
    openai) export OPENAI_BASE_URL="$2/v1" OPENAI_API_KEY=${MOCK_KEY:-sk-dummy-mock};;
    # The path says which provider the mock speaks for: OpenRouter's usage shape (cost, cache writes) is its alone.
    openrouter) export OPENROUTER_BASE_URL="$2/openrouter/v1" OPENROUTER_API_KEY=${MOCK_KEY:-sk-dummy-mock};;
    # A key from the real environment is replaced, not inherited: the mock must never see it.
    openai-compat) export OPENAI_COMPAT_BASE_URL="$2/v1" OPENAI_COMPAT_API_KEY=${MOCK_KEY:-sk-dummy-mock};;
  esac
}

# The selftests (and only they) must never reach a public API: every provider's base URL points at a closed loopback port
# unless a scenario sets its own mock (provider_env_mock exports the mock's URL over it). A selftest path that forgot a mock
# then fails with "Connection refused" instead of calling api.openai.com with a dummy key. The names are the base URLs of HANDOVER_NAMES.
LOOPBACK_GUARD_URL=http://127.0.0.1:1
kit_loopback_guard() {
  local n
  for n in "${HANDOVER_NAMES[@]}"; do
    case $n in
      *_BASE_URL) export "$n=$LOOPBACK_GUARD_URL";;
      # An inherited proxy (even a closed one) would carry the loopback requests too: none is left, in either case.
      *[Pp][Rr][Oo][Xx][Yy]) unset "$n";;
    esac
  done
}

# Project code (the task setup, reference solutions, git in the workdir, git apply, the checks) must not see a provider
# credential: the model can edit that code, and a key in its environment is a key it can read. So it never runs with the
# caller's environment minus the names we know of (a denylist misses names bash cannot even read: `-`, `.`, raw non-UTF-8
# bytes), but from an EMPTY environment plus the allowlist below. Usage after sourcing this file:
#   clean_env_args                       fills CLEAN_ENV;   env "${CLEAN_ENV[@]}" [NAME=value ...] command ...
#   check_env_args                       fills CHECK_BASE_ENV:  CLEAN_ENV plus the variables a check is handed (ADER_SESSION, ...)
#   agent_env_args <model>               fills AGENT_ENV (CLEAN_ENV plus ader's non-secret settings) and AGENT_SECRET_NAMES
#   agent_run <timeout_s|0> ader ...     starts ader from AGENT_ENV; the credentials reach it through a pipe, never argv, environment or disk
# Allowlist: PATH HOME USER LOGNAME SHELL TERM TMPDIR TZ LANG LANGUAGE and every LC_* (as far as set), and the kit's own
# non-secret variables: KIT and SPIKE_WORK (the scripts), BUN_INSTALL and the XDG_* directories (bun's cache and config).
# Anything else a script needs is passed explicitly after the array (the checks get ADER_SESSION, ADER_AUDIT, ADER_FINAL).
CLEAN_NAMES=(PATH HOME USER LOGNAME SHELL TERM TMPDIR TZ LANG LANGUAGE KIT SPIKE_WORK BUN_INSTALL XDG_CACHE_HOME XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME)
# What ader (not project code) may also see and that is no secret: where its global config is, and the certificate settings.
AGENT_PLAIN_NAMES=(ADER_CONFIG_HOME SSL_CERT_FILE SSL_CERT_DIR)
# Proxy settings can carry a password (http://user:pass@host), so they travel like a credential.
AGENT_NAMES=(http_proxy https_proxy all_proxy no_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY)
# What a check is handed besides the clean environment (run.sh and rescore.sh pass them explicitly, a direct run may export them).
CHECK_NAMES=(ADER_SESSION ADER_AUDIT ADER_FINAL B4_MAX_WALL_S)

# Appends NAME=value for each NAME that is set; the names are ours, all valid identifiers.
_pick() { local n; for n in "$@"; do [ -n "${!n+x}" ] && _OUT+=("$n=${!n}"); done; return 0; }
clean_env_args() { _OUT=(-i); _pick "${CLEAN_NAMES[@]}" ${!LC_@}; CLEAN_ENV=("${_OUT[@]}"); }
check_env_args() { clean_env_args; _OUT=("${CLEAN_ENV[@]}"); _pick "${CHECK_NAMES[@]}"; CHECK_BASE_ENV=("${_OUT[@]}"); }

# The variables ader reads for a model's provider (crates/llm/src/provider.rs); the other providers' stay out. Fills
# AGENT_SECRET_NAMES: those and the proxy settings.
agent_secret_names() {
  local own=()
  case "$(provider_of "${1:-none}")" in
    anthropic) own=(ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL);;
    openai) own=(OPENAI_API_KEY OPENAI_BASE_URL);;
    openrouter) own=(OPENROUTER_API_KEY OPENROUTER_BASE_URL);;
    openai-compat) own=(OPENAI_COMPAT_API_KEY OPENAI_COMPAT_BASE_URL);;
  esac
  AGENT_SECRET_NAMES=("${AGENT_NAMES[@]}" ${own[@]+"${own[@]}"})
}

agent_env_args() {
  agent_secret_names "$1"
  _OUT=(-i); _pick "${CLEAN_NAMES[@]}" ${!LC_@} "${AGENT_PLAIN_NAMES[@]}"; AGENT_ENV=("${_OUT[@]}")
}

# The credentials a runner holds. A runner (run.sh, rescore.sh, gate.sh, selftest.sh) must not carry them in its
# environment or arguments: every project command it starts descends from it and can read /proc/<pid>/environ and
# /proc/<pid>/cmdline of its ancestors. So its first command is kit_enter: if the environment is not already the
# allowlist below, it moves the selected provider variables (the model's, see agent_secret_names) into an inherited pipe
# and starts the script again from an empty environment plus the allowlist. The new process reads the pipe into the
# array KIT_SECRETS ("NAME=value" entries, shell memory only: never exported, never on a command line) and closes it.
# What a runner starts with the credentials is described at agent_run.
# A runner may be started by another runner (gate.sh starts run.sh) with its environment already clean and the pipe
# on descriptor 7. Whether the environment is clean is decided by looking at it (/proc/<pid>/environ, so names bash
# cannot read count too), never by a flag the caller could set. ADER_KIT_REEXEC only stops a loop: it is in the
# environment of the process that was started again and means "if this is still not clean, give up".
RUNNER_NAMES=(ADER ADER_TOKENS ADER_EXEC_WANT RESULTS_DIR PRIOR_MAX_NANO ALLOW_UNMETERED_COST DRAHT DRAHT_TOOLS GATE_DRY GATE_RESULTS MOCK_ECHO MOCK_TURN1_COST MOCK_OMIT_CACHE C1_THRESHOLD)

# What bash itself puts into the environment of a command it starts (the last command, the directory, the shell level).
BASH_NAMES=(_ PWD OLDPWD SHLVL)

# Whether every name in this process's initial environment is one of the arguments, BASH_NAMES or LC_*.
kit_env_within() {
  local entry name n
  while IFS= read -r -d '' entry; do
    name="${entry%%=*}"
    case $name in LC_*) continue;; esac
    for n in "$@" "${BASH_NAMES[@]}"; do [ "$name" = "$n" ] && continue 2; done
    return 1
  done < "/proc/$$/environ" 2>/dev/null || return 1
}

# Fills KIT_SECRETS with the variables agent_secret_names lists for $1 that are set in the environment.
kit_collect_secrets() {
  local n
  KIT_SECRETS=()
  agent_secret_names "$1"
  for n in "${AGENT_SECRET_NAMES[@]}"; do [ -n "${!n+x}" ] && KIT_SECRETS+=("$n=${!n}"); done
  return 0
}

# A model argument ends up in meta.txt, the results directory's name and stdout: if it holds a configured credential (a key
# pasted where the model belongs), nothing may be written. $1 the runner, $2 the argument. Checks every provider's key variable
# of the environment and the held KIT_SECRETS; a value shorter than the minimum a credential has (16 bytes) is no credential.
# The error says nothing of the value.
kit_refuse_credential_in() {
  local self="$1" text="$2" e v n
  [ -n "$text" ] || return 0
  for n in ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN OPENAI_API_KEY OPENROUTER_API_KEY OPENAI_COMPAT_API_KEY; do
    v="${!n-}"
    kit_text_holds_credential "$text" "$v" && kit_credential_refusal "$self"
  done
  for e in ${KIT_SECRETS[@]+"${KIT_SECRETS[@]}"}; do
    kit_text_holds_credential "$text" "${e#*=}" && kit_credential_refusal "$self"
  done
  return 0
}

kit_credential_refusal() { echo "$1: the model argument contains a configured credential value; not starting (the value is not shown)" >&2; exit 1; }

# Whether $1 holds the credential $2, as ader reads it: the value as it is and trimmed of whitespace. The minimum (16) is bytes, not
# characters, whatever the locale: a value of eight two-byte characters is a credential. A value that is blank is no credential.
kit_text_holds_credential() {
  local text="$1" raw="$2" form len trimmed
  trimmed=$(kit_trim "$raw"; printf x); trimmed="${trimmed%x}"
  [ -n "$trimmed" ] || return 1
  for form in "$raw" "$trimmed"; do
    len=$(LC_ALL=C; echo "${#form}")
    [ "$len" -ge 16 ] || continue
    case $text in *"$form"*) return 0;; esac
  done
  return 1
}

# $1 without the leading and trailing whitespace ader trims (Rust's `str::trim`: the Unicode White_Space set, the no-break space
# and the line separators included), byte-wise so that the locale does not matter. Builtins only.
kit_trim() {
  local LC_ALL=C v="$1" p changed=1
  local ws=(" " $'\t' $'\n' $'\v' $'\f' $'\r' $'\xc2\x85' $'\xc2\xa0' $'\xe1\x9a\x80' $'\xe2\x80\x80' $'\xe2\x80\x81' $'\xe2\x80\x82'
    $'\xe2\x80\x83' $'\xe2\x80\x84' $'\xe2\x80\x85' $'\xe2\x80\x86' $'\xe2\x80\x87' $'\xe2\x80\x88' $'\xe2\x80\x89' $'\xe2\x80\x8a'
    $'\xe2\x80\xa8' $'\xe2\x80\xa9' $'\xe2\x80\xaf' $'\xe2\x81\x9f' $'\xe3\x80\x80')
  while [ "$changed" = 1 ]; do
    changed=0
    for p in "${ws[@]}"; do
      while [[ $v == "$p"* ]]; do v="${v#"$p"}"; changed=1; done
      while [[ $v == *"$p" ]]; do v="${v%"$p"}"; changed=1; done
    done
  done
  printf '%s' "$v"
}

# First command of a runner: kit_enter "$0" "<model or empty>" "$@".
kit_enter() {
  local self="$1" model="$2" e; shift 2
  KIT_SECRETS=()
  if kit_env_within "${CLEAN_NAMES[@]}" "${RUNNER_NAMES[@]}" "${AGENT_PLAIN_NAMES[@]}" "${CHECK_NAMES[@]}" ADER_KIT_REEXEC; then
    unset ADER_KIT_REEXEC
    if { : <&7; } 2>/dev/null; then
      # A handover that is cut off, repeats a name or carries a foreign one is not a smaller set of credentials: stop.
      handover_read 7 || { echo "$self: the credential handover is refused (${HANDOVER_WHY}), not starting" >&2; exit 125; }
      KIT_SECRETS=(${HANDOVER_ENTRIES[@]+"${HANDOVER_ENTRIES[@]}"})
    fi
    kit_refuse_credential_in "$self" "$model"
    # Only 0-2 stay: no pipe (this one, or the copy bash makes for the process substitution) goes on to the children.
    for e in /proc/$$/fd/*; do
      e="${e##*/}"
      case $e in 0|1|2|255) ;; *) eval "exec $e<&-" 2>/dev/null;; esac
    done
    return 0
  fi
  [ -z "${ADER_KIT_REEXEC+x}" ] || { echo "$self: cannot start from a clean environment" >&2; exit 1; }
  [ -z "$model" ] || kit_collect_secrets "$model"
  kit_refuse_credential_in "$self" "$model"
  _OUT=(-i); _pick "${CLEAN_NAMES[@]}" ${!LC_@} "${RUNNER_NAMES[@]}" "${AGENT_PLAIN_NAMES[@]}" "${CHECK_NAMES[@]}"
  # exec -c: the env process itself starts with an empty environment, so the exported credentials of this process are not in
  # its /proc/<pid>/environ for the instant before it execs bash; env then sets the allowlist.
  exec -c env "${_OUT[@]}" ADER_KIT_REEXEC=1 bash "$self" "$@" 7< <(printf '%s\0' ${KIT_SECRETS[@]+"${KIT_SECRETS[@]}"})
}

# provider_env_check on the held credentials, in a subshell: they are exported only there.
kit_provider_env_check() {
  ( local e; for e in ${KIT_SECRETS[@]+"${KIT_SECRETS[@]}"}; do export "$e"; done; provider_env_check "$1" )
}

# Dry runs (gate.sh): KIT_SECRETS become the mock's dummy key and URL ($1 model, $2 URL as for provider_env_mock); the
# caller's real credentials and proxies are dropped, so nothing real can reach the mock.
kit_mock_secrets() {
  local e n
  KIT_SECRETS=()
  while IFS= read -r -d '' e; do KIT_SECRETS+=("$e"); done < <(
    provider_env_mock "$1" "$2"; agent_secret_names "$1"
    for n in "${AGENT_SECRET_NAMES[@]}"; do [ -n "${!n+x}" ] && printf '%s=%s\0' "$n" "${!n}"; done)
}

# Starts a program from AGENT_ENV, after `timeout <s>` unless <s> is 0. The credentials (KIT_SECRETS) reach it through descriptor 3,
# a pipe: they are in no argument list (readable by every process of the same user through /proc/<pid>/cmdline), no file,
# and, as env -i starts every link of the chain, in no environment but the program's own. The chain is
# [timeout] -> agent-exec.sh -> program. The pipe is filled by a builtin printf of the launching shell, so no program carries
# them in an argument either. See lib/agent-exec.sh for the two modes:
#   agent_run <s> ader ...      ader reads the pipe itself (ADER_CREDENTIALS_FD=3): not even ader's environment holds them
#   agent_run_env <s> prog ...  the credentials become the program's environment (draht, which reads its key from there)
_agent_run() {
  local mode="$1" secs="$2"; shift 2
  if [ "$secs" = 0 ]; then
    env "${AGENT_ENV[@]}" bash "$KIT/lib/agent-exec.sh" "$mode" "$@" 3< <(printf '%s\0' ${KIT_SECRETS[@]+"${KIT_SECRETS[@]}"})
  else
    env "${AGENT_ENV[@]}" timeout "$secs" bash "$KIT/lib/agent-exec.sh" "$mode" "$@" 3< <(printf '%s\0' ${KIT_SECRETS[@]+"${KIT_SECRETS[@]}"})
  fi
}
agent_run() { _agent_run fd "$@"; }
agent_run_env() { _agent_run env "$@"; }
