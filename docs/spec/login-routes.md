# Login routes

Agent login routes: shared credential-isolation rules, generated configuration mounts, and provider contracts. Back to [ARCHITECTURE.md](../ARCHITECTURE.md).

## Shared login-route rules

A login route has the form `{ "login": AGENT }`. pinfold owns the origin, its routed hosts, and its named authentication channels.

- **Uniqueness:** at most one login route per agent per spec, or for Pi one per Pi provider; otherwise refuses as `spec`.
- **Upstream override:** an optional `to` replaces the upstream the proxy dials, checked like an injecting route's target ([proxy.md](proxy.md#routes-and-scoping)) but on any port. The box still reaches the agent's own hosts on port `443`.
- **Agent precedence:** routes generate native read-only configuration for the whole box. Agent precedence remains in force: Claude's managed env overrides user settings and inherited env; Codex's user config, supported project settings, and explicit options override its system layer. Project-local `model_provider` is ignored.
- **Scoping:** optional `methods` and `paths` apply as for injecting routes ([proxy.md](proxy.md#method-and-path-scoping)), except `github` refuses `paths` as `spec`.
- **Order:** validation precedes credential refresh, DNS resolution, and upstream connection.

### Credential header stripping

On every login route, the proxy drops every occurrence (whole fields, including comma-separated values) of the following headers, ignoring ASCII case:

`Authorization`, `X-Api-Key`, `Api-Key`, `X-Goog-Api-Key`, `X-Auth-Token`, `X-Access-Token`, `ChatGPT-Account-ID`, `OpenAI-Organization`, `OpenAI-Project`, `Cookie`, `Cookie2`, and every header whose name begins with `Proxy-`.

`Host` is regenerated and trusted authentication is appended *after* `Connection`-nominated and credential header removal, so a `Connection` nomination cannot suppress injected credentials.

### Credential query refusal

Split the raw query on `&` and `;`, then split each field at its first `=` (including fields without `=`). Strictly percent-decode names once, map `+` to space, and compare ignoring ASCII case while treating `_` as `-`.

- Refuse with 403 `login credential query` if any decoded name matches: `key`, `api_key`, `api-key`, `apikey`, `x-api-key`, `access_token`, `refresh_token`, `id_token`, `auth_token`, `bearer_token`, `token`, `client_secret`, `authorization`, `chatgpt-account-id`, `openai-organization`, `openai-project`.
- Validate percent escapes throughout the query; any invalid escape returns 400 `malformed request`.
- Preserve accepted query bytes exactly. Do not recursively decode or inspect bodies.

Only the trusted authentication fields listed per provider below are appended. Guest and host credentials are never merged. Refusal reasons contain no query text, header values, or helper output.

### Generated-config mounts and placeholders

Login routes alone generate read-only configuration holding placeholder credentials (never host secrets). A box with a routed host also receives its CA bundle ([proxy.md](proxy.md#tls-interception-and-box-trust)).

| Provider | Generated file path (read-only) |
|---|---|
| Claude | `/etc/claude-code/managed-settings.json` |
| Codex | `/etc/codex/config.toml` |
| Pi | `$HOME/.pi/agent/extensions/pinfold-login/index.ts` |

- Each containing directory is one mount (counting toward the 13-device cap in [storage.md](storage.md#mounts-and-share-admission)).
- Pi mounts only the `pinfold-login` subdirectory; sibling extensions remain.
- Pi routes require an absolute plain `HOME` on a writable disk, including explicit images without profiles.
- Generated mount paths may not overlap each other or a caller mount, contain a disk destination, or sit below a read-only disk. Paths are compared after lexical normalization.
- Generated file contents never enter the home disk.

## Providers

### Claude

`{ "login": "claude", "from": VAR }`, where `$VAR` is a `claude setup-token` token read per the `from` rules in [box.md](box.md).

- **Origin / routed host:** `https://api.anthropic.com`, served at `api.anthropic.com`.
- **Header set:** `Authorization: Bearer $VAR`.
- **Generated config:** `/etc/claude-code/managed-settings.json` sets a placeholder `CLAUDE_CODE_OAUTH_TOKEN` and a blank `ANTHROPIC_API_KEY`.

### GitHub

`{ "login": "github", "from": VAR }`, where `$VAR` is a GitHub token read per the `from` rules in [box.md](box.md). Refuses `paths` as `spec`.

| Routed host | Purpose | Header set |
|---|---|---|
| `github.com` | Git smart HTTP | `Authorization: Basic` with standard padded base64 of `x-access-token:$VAR` |
| `api.github.com` | REST and GraphQL | `Authorization: Bearer $VAR` |
| `uploads.github.com` | Release uploads (including followed `upload_url` targets) | `Authorization: Bearer $VAR` |

- **Upstream override (`to`):** names one origin serving Git at its root, the API under `/api/v3`, and uploads under `/api/uploads` (so `api.github.com/PATH` goes to `TO/api/v3/PATH`).
- **Signed redirects:** also allows exact hosts `release-assets.githubusercontent.com` and `codeload.github.com` (`gh release download` redirect targets), passed through without a credential.
- **Box env:** sets `GH_TOKEN` to a placeholder, and sets `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_n`, and `GIT_CONFIG_VALUE_n` to configure `url.https://github.com/.insteadOf` = `git@github.com:`. No file is mounted. A caller env entry naming any of these variables refuses as `spec`, naming it.
- **Unsupported:** `gh run download` is not supported.

### Codex

`{ "login": "codex" }` uses the host's own Codex login in whatever store Codex keeps it.

- **Helper exchange:** runs the pinned host helper `codex-app-server` ([operations.md](operations.md)) with the built-in `openai` provider forced and `up`'s environment, sending JSON-RPC `initialize` and `getAuthStatus { includeToken: true }` on stdio. Codex refreshes and writes its own store; pinfold never reads it and holds the token in memory only.
- **Token requirements:** the JWT must carry a future `exp` and an account id.
- **Origin / routed host:** `https://chatgpt.com`, served at `chatgpt.com`.
- **Headers set:** `Authorization: Bearer <token>` and `ChatGPT-Account-ID: <account_id>`.
- **Refresh:** within 5 minutes of `exp`, the proxy asks the helper again under one host-wide lock, at most once a minute per box. A request on a lapsed token refuses and logs `login lapsed`.
- **Lock and deadlines:** an ask encountering the held login lock prints `login-busy` once on stderr before waiting. Lock acquisition and helper exchange share a 30 s deadline. The helper runs in its own process group; the exchange's end (cancellation included) kills that group and reaps the helper.
- **Output bounds:** helper stdout is bounded to 256 KiB total and 64 KiB per line. Helper errors never include its output.
- **Generated config:** `/etc/codex/config.toml` selects a custom provider with `base_url = "https://chatgpt.com/backend-api/codex"`, `wire_api = "responses"`, `requires_openai_auth = false`, and `supports_websockets = false`.

### Pi

`{ "login": "pi", "provider": P, "from": VAR }` (where `$VAR` is that provider's API key, or a `claude setup-token` token for `anthropic-subscription`), or `{ "login": "pi", "provider": "openai-codex" }` (using the host's Codex login as above).

- With a `codex` route in the same box, both share one token and one refresh; the helper is asked once at start.
- Refused as `spec`: a missing or unknown `P`, `from` with `openai-codex`, two routes for the same Pi provider (`anthropic` and `anthropic-subscription` both map to Pi's `anthropic`), or `provider` on any other login route.
- Each entry is served at its origin's host:

| `P` | Pi provider | Origin | Header set |
|---|---|---|---|
| `openrouter` | `openrouter` | `https://openrouter.ai` | `Authorization: Bearer $VAR` |
| `openai` | `openai` | `https://api.openai.com` | `Authorization: Bearer $VAR` |
| `anthropic` | `anthropic` | `https://api.anthropic.com` | `X-Api-Key: $VAR` |
| `anthropic-subscription` | `anthropic` | `https://api.anthropic.com` | `Authorization: Bearer $VAR` |
| `google` | `google` | `https://generativelanguage.googleapis.com` | `X-Goog-Api-Key: $VAR` |
| `openai-codex` | `openai-codex` | `https://chatgpt.com` | `Authorization: Bearer` and `ChatGPT-Account-ID` from the host login |

- Remaining headers (including `anthropic-version` and `anthropic-beta` unless nominated by `Connection`) pass unchanged. Every path under the origin is forwarded, responses stream as received, and non-credential query parameters (such as `?alt=sse` on Google) are preserved byte-for-byte.
- **Autoload extension:** gives each routed provider a placeholder key and its origin's built-in base URL, preserving Pi's built-in models. The `openai-codex` placeholder is an unsigned JWT with a placeholder account id.
- A stored `/login` credential still wins in Pi; the route replaces its token, and Pi's refresh bypasses the route.
