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

# Provider credentials and endpoints in this environment: every ANTHROPIC_*, OPENAI_* (incl. OPENAI_COMPAT_*) and
# OPENROUTER_* variable.
# Read from the real environment by node (a kit dependency): bash can neither list nor unset a name with a `-` or a `.`, and
# neither `compgen` (missing in the bash of nix develop) nor `env -0` (not every env has it) is needed. NUL-separated names,
# then the marker END, which no name can equal: without it the listing failed. OPENAI_ also covers OPENAI_COMPAT_.
CRED_JS='const k = Object.keys(process.env).filter((n) => /^(ANTHROPIC|OPENAI|OPENROUTER)_/.test(n)); process.stdout.write(k.map((n) => n + "\0").join("") + "END\0")'
credential_vars() { node -e "$CRED_JS"; }

# Fill STRIP_ALL (env -u arguments removing every one of them) and, with a model, STRIP_OTHERS (all except the variables
# that model's own provider reads). The task's checks and every other command that runs project code (git in the
# workdir can run a configured filter or fsmonitor) get STRIP_ALL: the model can edit that code, and a key in its
# environment is a key it can read. Only the ader invocation gets its provider's variables, via STRIP_OTHERS.
strip_args() {
  local keep v left listed
  case "$(provider_of "${1:-none}")" in
    anthropic) keep=" ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL ";;
    openai) keep=" OPENAI_API_KEY OPENAI_BASE_URL ";;
    openrouter) keep=" OPENROUTER_API_KEY OPENROUTER_BASE_URL ";;
    openai-compat) keep=" OPENAI_COMPAT_API_KEY OPENAI_COMPAT_BASE_URL ";;
    *) keep=" ";;
  esac
  STRIP_ALL=(); STRIP_OTHERS=(); listed=
  while IFS= read -r -d '' v; do
    [ "$v" = END ] && { listed=1; continue; }
    STRIP_ALL+=(-u "$v")
    case "$keep" in *" $v "*) ;; *) STRIP_OTHERS+=(-u "$v");; esac
  done < <(credential_vars)
  [ -n "$listed" ] || { echo "provider-env: cannot list the provider credentials in the environment; refusing to go on" >&2; exit 1; }
  # Fail closed: a child started with STRIP_ALL must see none of them. If it does (or cannot be asked), nothing that runs
  # project code may go on.
  left=$(env ${STRIP_ALL[@]+"${STRIP_ALL[@]}"} node -e 'process.stdout.write(String(Object.keys(process.env).filter((n) => /^(ANTHROPIC|OPENAI|OPENROUTER)_/.test(n)).length))' 2>/dev/null) || left=failed
  [ "$left" = 0 ] || { echo "provider-env: cannot remove the provider credentials from the environment of project code; refusing to go on" >&2; exit 1; }
}
