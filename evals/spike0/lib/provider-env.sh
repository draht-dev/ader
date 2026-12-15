# Sourced by run.sh and gate.sh: which environment an ader model string needs. ader reads keys and base URLs from the
# environment only (never from ader.toml), so the kit checks the same variables before it starts a long run.
#   anthropic/<id>                  ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN, ANTHROPIC_BASE_URL optional
#   openai/<id>                     OPENAI_API_KEY (optional when OPENAI_BASE_URL is set), OPENAI_BASE_URL optional
#   openrouter/<vendor>/<id>        OPENROUTER_API_KEY, OPENROUTER_BASE_URL optional
#   openai-compat/<id>              OPENAI_COMPAT_BASE_URL (llama.cpp, vLLM, Ollama /v1), OPENAI_COMPAT_API_KEY optional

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
    openrouter) export OPENROUTER_BASE_URL="$2/v1" OPENROUTER_API_KEY=${MOCK_KEY:-sk-dummy-mock};;
    # A key from the real environment is replaced, not inherited: the mock must never see it.
    openai-compat) export OPENAI_COMPAT_BASE_URL="$2/v1" OPENAI_COMPAT_API_KEY=${MOCK_KEY:-sk-dummy-mock};;
  esac
}

# Project code (the task setup, reference solutions, git in the workdir, git apply, the checks) must not see a provider
# credential: the model can edit that code, and a key in its environment is a key it can read. So it never runs with the
# caller's environment minus the names we know of (a denylist misses names bash cannot even read: `-`, `.`, raw non-UTF-8
# bytes), but from an EMPTY environment plus the allowlist below. Usage after sourcing this file:
#   clean_env_args                       fills CLEAN_ENV;   env "${CLEAN_ENV[@]}" [NAME=value ...] command ...
#   agent_env_args <model>               fills AGENT_ENV: CLEAN_ENV plus that model's own provider variables, for ader itself
# Allowlist: PATH HOME USER LOGNAME SHELL TERM TMPDIR TZ LANG LANGUAGE and every LC_* (as far as set), and the kit's own
# non-secret variables: KIT and SPIKE_WORK (the scripts), BUN_INSTALL and the XDG_* directories (bun's cache and config).
# Anything else a script needs is passed explicitly after the array (the checks get ADER_SESSION, ADER_AUDIT, ADER_FINAL).
CLEAN_NAMES=(PATH HOME USER LOGNAME SHELL TERM TMPDIR TZ LANG LANGUAGE KIT SPIKE_WORK BUN_INSTALL XDG_CACHE_HOME XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME)
# What ader (not project code) may also see: the proxy and certificate settings of its connection.
AGENT_NAMES=(http_proxy https_proxy all_proxy no_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY SSL_CERT_FILE SSL_CERT_DIR)

# Appends NAME=value for each NAME that is set; the names are ours, all valid identifiers.
_pick() { local n; for n in "$@"; do [ -n "${!n+x}" ] && _OUT+=("$n=${!n}"); done; return 0; }
clean_env_args() { _OUT=(-i); _pick "${CLEAN_NAMES[@]}" ${!LC_@}; CLEAN_ENV=("${_OUT[@]}"); }

# The variables ader reads for a model's provider (crates/llm/src/provider.rs); the other providers' stay out.
agent_env_args() {
  local own=()
  case "$(provider_of "${1:-none}")" in
    anthropic) own=(ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL);;
    openai) own=(OPENAI_API_KEY OPENAI_BASE_URL);;
    openrouter) own=(OPENROUTER_API_KEY OPENROUTER_BASE_URL);;
    openai-compat) own=(OPENAI_COMPAT_API_KEY OPENAI_COMPAT_BASE_URL);;
  esac
  _OUT=(-i); _pick "${CLEAN_NAMES[@]}" ${!LC_@} "${AGENT_NAMES[@]}" ${own[@]+"${own[@]}"}; AGENT_ENV=("${_OUT[@]}")
}
