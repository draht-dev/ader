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
    openai-compat) export OPENAI_COMPAT_BASE_URL="$2/v1";;
  esac
}
