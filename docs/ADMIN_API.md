# Admin API

The website (`web/internal/adminapi`) exposes a small JSON API that the launcher uses for server administration:
status, start/stop/restart, account creation, the worldserver console, server settings and the bots' chat model.
Administration routes are under `/api/admin/`. Player account routes are under `/api/account/`.
Answers carry machine codes (`"error": "forbidden"`), never prose; the launcher translates them.

## Authentication

```
Authorization: Bearer <launcher token>
```

The launcher token is the 64-hex token bnetserver hands out at `/bnetserver/launcher/remember/`. The website
checks, in order:

1. the header is `Bearer` followed by exactly 64 hex characters;
2. `SHA-256(token)` (of the token text as given, uppercase hex, the way bnetserver stores it) matches a row of
   `auth.battlenet_launcher_tokens` with `expires > UNIX_TIMESTAMP()`;
3. the Battle.net account of that row (`account_id`) owns a game account (`auth.account.battlenet_account`)
   whose `auth.account_access.SecurityLevel` for every realm (`RealmID` -1) is at least 3 (administrator). A level
   on one realm only does not count: on a login with several realms, a test realm's administrator is not the server's.

| Result | Status | Body |
|---|---|---|
| missing, malformed, unknown or expired token | 401 | `{"error":"unauthorized"}` |
| valid token, not an administrator | 403 | `{"error":"forbidden"}` |
| too many 401/403 from this IP in the last hour | 429 | `{"error":"rate_limited"}` |
| auth database unreachable | 503 | `{"error":"database_unavailable"}` |

The token is looked up by its hash and never logged. Failed authentications are counted per client IP (the last
`X-Forwarded-For` entry, like the sign-up limiter); `ADMIN_AUTH_FAILURES_PER_IP_PER_HOUR` (default 10) of them
block that IP for the rest of the hour, even with a good token. The API is read-only on the database: it does not
touch `last_used` / `expires` of the token.

Every admin action is logged at INFO with the administrator's e-mail and Battle.net id. Passwords never are:
`bnetaccount create`, `bnetaccount set password`, `bnetaccount password`, `account create`,
`account set password` and `account password` are logged with their password arguments replaced by `***`.

## The player's own account: `GET /api/account/me`

Outside `/api/admin/`, for **every** logged-in player: the launcher asks it to name the account. Same `Authorization:
Bearer <launcher token>` and the same checks 1 and 2 above (and the same per-IP failure count), without the
administrator check.

```json
{"battleTag": "Arthas#4821"}
```

`battleTag` is `auth.battlenet_accounts.battle_tag`, `""` when the account has none (made before sign-up asked for a
name). The launcher then names the account after its e-mail.

## Shop balance

`GET /api/account/wallet?gameAccount=42%232` uses the same player authentication as `/api/account/me`.
`gameAccount` is the game account name from the launcher login, such as `42#2`. The API only looks up game accounts
owned by the token's Battle.net account. An empty name selects its first game account by ID.

The response contains `{"balance": 125}`. It reads `auth.account_shop_points.Points` and returns `0` for an owned
game account without a points row. An unowned or missing game account receives `404` with
`{"error":"game_account_not_found"}`. Wallet responses use `Cache-Control: no-store`.

## Endpoints

### `GET /api/admin/me`

```json
{"admin": true, "accounts": [{"id": 2, "name": "WoW1", "security": 3}]}
```

All game accounts of the Battle.net account; `name` is `WoW` + the part after `#` of the username, as bnetserver
shows it; `security` is the SecurityLevel for every realm, `RealmID` -1 (0 when none).

### `GET /api/admin/status`

```json
{
  "orchestrator": "kubernetes",
  "components": [
    {"name": "worldserver", "state": "running", "ready": true, "replicas": 1,
     "image": "forever-trinitycore:bots-f036e320df", "restarts": 0, "since": "2026-12-12T10:00:00Z"},
    {"name": "bnetserver", "state": "running", "ready": true, "replicas": 1, "image": "...", "restarts": 1,
     "since": "2026-12-12T09:40:00Z"}
  ],
  "players_online": 1, "players": ["Arthas"], "bots_online": 8,
  "realm": {"name": "Forever", "online": true}
}
```

- `orchestrator`: `kubernetes` when the website runs in a pod (`KUBERNETES_SERVICE_HOST` set), else `none`.
- Kubernetes components come from the Deployment and its pods, or from the StatefulSet when there is no Deployment
  (kind-compose runs every service as one); pods are found with the workload's own `spec.selector` (`app=<name>` in
  the kustomize manifests, `kind-compose/service=<name>` under kind-compose). `replicas` is `spec.replicas`;
  `ready` is ready and updated replicas >= `replicas` > 0 (for a StatefulSet ready replicas alone: an OnDelete one
  keeps its updated count behind until its pods are recreated); `state` is `stopped` (0 replicas), `running` (ready),
  `starting` (otherwise) or `unknown` (the API could not be read); `image`, `restarts` and `since` (start time of
  the newest running container) are those of the container named like the component (not the `bot-bridge`
  sidecar).
- With `none` (Docker Compose) components are only probed over TCP (worldserver `WORLD_HOST:WORLD_PORT`,
  bnetserver `BNET_HOST:BNET_PORT`, default `bnetserver:1119`): `running` if the port answers, else `unknown`;
  `image` is empty, `restarts` 0, `since` null.
- A real player is an online character (`characters.characters.online = 1`) whose account is not a bot: not in
  `characters.playerbot_v2_account`, not the auction-house bot (account 2000000001), and without an
  `@PLAYERBOT-V2.LOCAL` e-mail. `bots_online` is every other online character.
- `realm.name` is the first row of `auth.realmlist`; `realm.online` is whether the world port answers.

### `POST /api/admin/server`

```json
{"action": "start" | "stop" | "restart", "component": "worldserver" | "bnetserver" | "all", "force": false}
```

| Result | Status | Body |
|---|---|---|
| done (the orchestrator accepted it; the change happens after) | 202 | `{"ok":true}` |
| unknown action/component, `force` not a boolean | 400 | `{"error":"bad_request"}` |
| affects worldserver, real players online, `force` false | 409 | `{"error":"players_online","players":["Arthas"]}` |
| not running in Kubernetes | 501 | `{"error":"not_supported"}` |
| the Kubernetes API refused or failed | 502 | `{"error":"orchestrator_error"}` |

In Kubernetes: `start` scales the Deployment (or StatefulSet) to 1, `stop` to 0 (merge patch of
`deployments/<name>/scale` or `statefulsets/<name>/scale`), `restart` sets
`spec.template.metadata.annotations["kubectl.kubernetes.io/restartedAt"]` like `kubectl rollout restart`. A
StatefulSet that updates `OnDelete` (kind-compose's) ignores that annotation, so `restart` deletes its pods instead
and the StatefulSet recreates them. `all` acts on worldserver then bnetserver.

### `POST /api/admin/accounts`

```json
{"email": "player@example.com", "password": "Secret-pass1", "security": 0}
```

Runs `bnetaccount create <email> <password>` over SOAP; the game account it made comes from the answer
(`... with game account 42#1`). When `security` > 0, then runs `account set gmlevel <game account> <security> -1`.
Answers `{"ok": true, "account": "42#1"}`. Validation uses the sign-up's rules; errors are 400 with
`invalid_email`, `invalid_password`, `invalid_security`, or the worldserver's own message (for example
`Account with this name already exist!`). When the account was created but the GM level failed, the 400 also
carries `"account"`.

### `GET /api/admin/accounts?q=<text>`

The accounts whose e-mail or BattleTag contains `q` (every account when it is empty), those with the highest level
first, at most 50 (`more` says there are others); bots are left out. `web/internal/adminapi` and `web/internal/accounts`.

```json
{
  "accounts": [
    {"id": 7, "email": "PLAYER@EXAMPLE.COM", "battleTag": "Arthas#4821",
     "gameAccounts": [{"id": 9, "name": "WoW1", "levels": [{"realm": -1, "security": 2}]}]}
  ],
  "more": false,
  "realms": [{"id": 70, "name": "Forever"}]
}
```

`levels` are the rows of `auth.account_access`: `realm` -1 is every realm; no row is a player (0). `realms` is
`auth.realmlist`. `q` over 100 characters: 400 `{"error":"bad_request"}`.

### `PUT /api/admin/accounts/{game account id}/level`

```json
{"security": 2, "realm": -1}
```

Runs `account set gmlevel <game account> <security> <realm>` over SOAP: `security` 0 (player) to 3 (administrator),
`realm` -1 (every realm) or a realm's id. The server keeps one or the other: a level on one realm **removes** the
account's level on every realm, and a level on every realm removes those on single realms.

| Result | Status | Body |
|---|---|---|
| done (the server writes it a moment later) | 200 | `{"ok":true}` |
| level not 0-3 / unknown realm | 400 | `{"error":"invalid_security"}` / `{"error":"invalid_realm"}` |
| no such game account, or not one of a Battle.net account | 404 | `{"error":"account_not_found"}` |
| a game account of the caller | 409 | `{"error":"own_account"}` |
| the worldserver refused it or is unreachable | 400 | `{"error":"<its message>"}` |

### `POST /api/admin/console`

```json
{"command": "server info"}
```

Runs the command over SOAP as the website's SOAP admin. `{"ok": true, "output": "..."}`, or
`{"ok": false, "output": "<error>"}` when the worldserver refused it or is unreachable. Empty or over 1000
characters: 400 `{"error":"bad_request"}`.

### `GET /api/admin/settings`

A fixed whitelist of server settings (`web/internal/adminapi`), grouped for the launcher:

```json
{
  "orchestrator": "kubernetes",
  "groups": [
    {"id": "bots", "settings": [
      {"key": "Playerbot.World.MaxBots", "label_key": "settings.bots.maxBots", "type": "int", "value": null,
       "default": 220, "min": 0, "max": 3000, "restart": "worldserver", "source": "override"}
    ]},
    {"id": "rates", "settings": ["..."]},
    {"id": "realm", "settings": ["..."]}
  ]
}
```

- `type`: `bool`, `int`, `float`, `string` or `builds` (a comma-separated list of client builds, `""` for none).
- `value`: the value we set, typed; `null` when we set nothing (the server's default applies).
- `default`: what the server uses when `value` is `null`. `min`/`max`: the range of a number, the length of a string.
- `label_key`: a stable id the launcher translates.
- `restart`: which component must restart for a change to apply (`all`: worldserver and bnetserver). Nothing is
  restarted here; use `POST /api/admin/server`.
- `source`: where it is stored in the ForeverCore server (branch `docker`, `docker/k8s/forever.yaml`):
  - `env`: a key of the ConfigMap `forever-env`, the environment of worldserver, bnetserver and the bot-bridge sidecar,
    read by `docker/entrypoint.sh` on every start. Booleans are stored as `"1"`/`"0"`.
  - `override`: a `Key = Value` line of `worldserver.conf` in the ConfigMap `overrides`. The entrypoint copies it to
    `worldserver.conf.d/zzzz-overrides.conf`, read last, so it wins over every other config file. When a key has
    several lines the last one counts, as for the server.

With `orchestrator` `none` (Docker Compose) there are no ConfigMaps: every `value` is `null`.

| Group | Key | Type | Default | Range | Restart | Source |
|---|---|---|---|---|---|---|
| bots | `Playerbot.World.Enable` | bool | true | | worldserver | override |
| bots | `Playerbot.World.MaxBots` | int | 220 | 0-3000 | worldserver | override |
| bots | `Playerbot.World.BotsPerPlayer` | int | 160 | 0-3000 | worldserver | override |
| bots | `Playerbot.World.CityBots` | int | 160 | 0-3000 | worldserver | override |
| bots | `Playerbot.World.ZoneBots` | int | 60 | 0-3000 | worldserver | override |
| bots | `Playerbot.World.CitySpawnPerTick` | int | 0 (= `SpawnPerTick`, 2) | 0-50 | worldserver | override |
| bots | `AuctionHouseBot.Seller.Enabled` | bool | true | | worldserver | override |
| bots | `BOT_BRIDGE` | bool | false | | worldserver | env |
| bots | `BOT_SWEARING` | bool | false | | worldserver | env |
| bots | `BOT_BRIDGE_MODEL` | string | `forevercore-bots` | 1-128 | worldserver | env |
| rates | `Rate.XP.Kill`, `Rate.XP.Quest`, `Rate.XP.Explore`, `Rate.Drop.Money`, `Rate.Reputation.Gain` | float | 1 | 0.1-20 | worldserver | override |
| realm | `REALM_NAME` | string | `Forever` | 1-32 | all | env |
| realm | `CLIENT_BUILD` | builds | `""` | | all | env |
| realm | `MMAP_PATHFINDING` | bool | false | | worldserver | env |

Defaults are the server's own: the bot keys from `zz-forever-bots.conf`, which the bots image puts in
`worldserver.conf.d` and which wins over `playerbot.conf.dist` (`CitySpawnPerTick` is only in the latter); the
rates and the auction house bot from `worldserver.conf.dist`, overridden by `zz-forever-bots.conf` for the seller;
the env keys from `entrypoint.sh` (`${VAR:-...}`), except `BOT_BRIDGE_MODEL`, which only `forever.yaml` sets.
The bot-bridge sidecar runs in the worldserver pod, so its settings restart worldserver.

Two things on the server can still win over the `Playerbot.World.*` numbers: any `Bots.*` line in a config file
replaces `MaxBots`, `BotsPerPlayer`, `CityBots` and `ZoneBots` (none ships), and a GM's `.bot population` choice in
game is kept in the characters database until `.bot population file`.

| Result | Status | Body |
|---|---|---|
| done | 200 | as above |
| the Kubernetes API refused or failed | 502 | `{"error":"orchestrator_error"}` |

### `PUT /api/admin/settings`

```json
{"values": {"Rate.XP.Kill": 2, "BOT_BRIDGE": false, "Playerbot.World.CitySpawnPerTick": null}}
```

Sets the given keys only; `null` goes back to the server default (removes the env key or the override line).
`BOT_BRIDGE_MODEL` is the exception: the sidecar's arguments need it, so `null` writes its default.

| Result | Status | Body |
|---|---|---|
| done | 200 | `{"ok":true,"restart":["worldserver","bnetserver"]}` |
| unknown key, wrong type, out of range | 400 | `{"error":"invalid_setting","key":"Rate.XP.Kill","reason":"out_of_range"}` |
| `values` missing or not an object | 400 | `{"error":"bad_request"}` |
| not running in Kubernetes | 501 | `{"error":"not_supported"}` |
| the Kubernetes API refused or failed | 502 | `{"error":"orchestrator_error"}` |

- Every value is checked before anything is written; one bad value writes nothing. `reason` is one of
  `unknown_key`, `not_bool`, `not_int`, `not_float`, `not_string`, `out_of_range`, `bad_length`, `bad_format`,
  `model_not_installed`.
  Booleans are JSON `true`/`false` (not 0/1), `int` keys refuse `10.0`, numbers are never strings.
  `REALM_NAME` has no leading or trailing space, no control character and no backslash (the entrypoint writes it
  into a MySQL string). `BOT_BRIDGE_MODEL` is letters, digits and `. _ : / @ + -`. `CLIENT_BUILD` is build
  numbers separated by commas (spaces are dropped), or `""`.
- `restart` lists the components (worldserver first) whose settings actually changed; setting a key to the value it
  already has changes nothing and restarts nothing.
- One merge patch per ConfigMap that changes, carrying the `resourceVersion` it was read at; when someone else
  changed it in between (409) it is read again and the patch rebuilt, up to 3 times. `forever-env` is written
  before `overrides`; if the second fails after the first, the answer is 502 and the first change stays.
- In `worldserver.conf` only the lines of the keys being changed are touched: replaced in place (later duplicate
  lines of that key are dropped), removed for `null`, or appended at the end. Comments, blank lines, other keys and
  the line endings stay as they are; the ConfigMap's other keys (`worldserver.conf.example`, ...) are not sent.

- A new `BOT_BRIDGE_MODEL` (different from the stored one) must be installed in Ollama when the bridge uses the
  in-cluster Ollama and Ollama answers, as for `POST /api/admin/bots/model/select`; otherwise
  `reason` is `model_not_installed` and nothing is written. A stopped or unreachable Ollama does not block it.

Other errors: a body that is not a JSON object is 400 `{"error":"invalid_json"}`.

### The bots' chat model

The bot-bridge sidecar (in the worldserver pod) asks the OpenAI-compatible server at `BOT_BRIDGE_URL` for the model
`BOT_BRIDGE_MODEL`, both from `forever-env`, read when worldserver starts. In the cluster that server is the
`bot-chat` Deployment and Service, which run Ollama (ForeverCore, branch `eks`, `docker/k8s/overlays/eks/bot-chat.yaml`). These
endpoints (`web/internal/adminapi`) manage its models, start and stop it, and choose the bots' model.

The website reaches Ollama at `OLLAMA_URL`; by default that is `BOT_BRIDGE_URL` of its own environment without the
trailing `/v1`, else `http://bot-chat:11434`. Model names follow the `BOT_BRIDGE_MODEL` rules (1-128 characters,
letters, digits and `. _ : / @ + -`); a name without a tag means `:latest`, as for Ollama, so `llama3.2` and
`llama3.2:latest` are the same model. A bad name is 400 `{"error":"invalid_model"}`.

#### `GET /api/admin/bots/model`

```json
{
  "in_cluster": true, "bridge_on": true, "bridge_url": "http://bot-chat:11434/v1", "active_model": "llama3.2:3b",
  "ollama": {"replicas": 1, "ready": true, "image": "ollama/ollama:0.40.18", "reachable": true, "version": "0.40.18"},
  "models": [{"name": "llama3.2:3b", "size": 2019393189, "modified": "2026-12-12T19:16:44.919878915Z"}],
  "pull": {"model": "qwen2.5:1.5b", "status": "pulling 6a0746a1ec1a", "completed": 400, "total": 1000,
           "done": false, "error": null, "started": "2026-12-12T19:30:00Z"}
}
```

- `bridge_on`, `bridge_url`, `active_model`: `BOT_BRIDGE`, `BOT_BRIDGE_URL` and `BOT_BRIDGE_MODEL` of `forever-env`
  (in Docker Compose, of the website's environment); `active_model` is `forevercore-bots` when unset.
- `in_cluster`: `bridge_url`'s host is an in-cluster model server: the `bot-chat` Service (Ollama) or `llama-gpu`
  (llama.cpp on the GPU), as `<name>`, `<name>.forever`, `<name>.forever.svc` or `<name>.forever.svc.cluster.local`.
- `ollama.replicas`, `ready` (ready replicas >= `replicas` > 0) and `image` come from the `bot-chat` Deployment
  (or StatefulSet); 0, false and `""` when it cannot be read or outside Kubernetes. `reachable` is whether Ollama
  answered `/api/tags`; `version` is its `/api/version` (null when not reachable).
- `models`: Ollama's `/api/tags` (`size` in bytes, `modified` is Ollama's `modified_at`); `[]` when not reachable.
- `pull`: the current or last pull (below), kept until the next one starts; null when none since the website started.

`forever-env` unreadable: 502 `{"error":"orchestrator_error"}`.

#### `POST /api/admin/bots/model/pull`

```json
{"model": "qwen2.5:1.5b"}
```

Answers 202 `{"ok":true}` and pulls in the background (Ollama's streamed `POST /api/pull`), inside the website's
process: only one pull at a time, a second one is 409 `{"error":"pull_running"}`. Its status, in `pull` of the GET:

| Field | |
|---|---|
| `model` | the model being pulled |
| `status` | Ollama's status text (`pulling manifest`, `pulling <digest>`, `verifying sha256 digest`, `writing manifest`, `success`); `starting` before its first line |
| `completed`, `total` | bytes of the layer being downloaded (Ollama reports layer by layer); 0 before the first layer |
| `done` | the pull ended, successfully or not |
| `error` | null, Ollama's error text (`pull model manifest: file does not exist`), `incomplete` when the stream ended before `success`, or the connection error's name (`ConnectError`) when Ollama could not be reached |
| `started` | when it was started (UTC) |

A pull is lost if the website restarts; Ollama keeps the layers it already has, so pulling again resumes.

#### `DELETE /api/admin/bots/model/{name}`

Deletes an installed model (`name` may contain `/`). 200 `{"ok":true}`; 409 `{"error":"model_active"}` when it is
`active_model`; 404 `{"error":"model_not_installed"}` when Ollama does not have it; 502
`{"error":"ollama_unavailable"}` when Ollama does not answer.

#### `POST /api/admin/bots/ollama`

```json
{"on": true}
```

Scales the `bot-chat` Deployment (or StatefulSet) to 1 (`true`) or 0 (merge patch of `deployments/bot-chat/scale`
or `statefulsets/bot-chat/scale`): 202 `{"ok":true}`.
`on` not a boolean: 400 `{"error":"bad_request"}`; outside Kubernetes 501 `{"error":"not_supported"}`; the
Kubernetes API refused or failed: 502 `{"error":"orchestrator_error"}`. Stopping Ollama while `bridge_on` leaves the
bots without chat until it runs again.

#### `POST /api/admin/bots/model/select`

```json
{"model": "qwen2.5:1.5b"}
```

Sets `BOT_BRIDGE_MODEL` in `forever-env` (the same guarded merge patch as `PUT /api/admin/settings`). Answers
200 `{"ok":true,"restart":["worldserver"]}`, or `"restart":[]` when it already was that model (nothing written).
Restart worldserver with `POST /api/admin/server` to apply it.

| Result | Status | Body |
|---|---|---|
| `in_cluster`, Ollama answers and does not have the model | 400 | `{"error":"model_not_installed"}` |
| not running in Kubernetes | 501 | `{"error":"not_supported"}` |
| the Kubernetes API refused or failed | 502 | `{"error":"orchestrator_error"}` |

When the bridge does not use the in-cluster Ollama, or Ollama does not answer (stopped), the model is not checked:
it can be chosen first and pulled once Ollama runs.

## Kubernetes permissions

The website runs as the ServiceAccount `forever-web` (`k8s/rbac.yaml`), bound by a Role in namespace `forever` to:

| API group | Resource | Names | Verbs |
|---|---|---|---|
| apps | deployments | worldserver, bnetserver | get, list, patch |
| apps | deployments/scale | worldserver, bnetserver | get, patch |
| (core) | pods | all in the namespace | get, list |
| apps | deployments, deployments/scale | bot-chat, llama-gpu | get, patch |
| apps | statefulsets, statefulsets/scale | worldserver, bnetserver, bot-chat, llama-gpu | get, patch |
| (core) | pods | worldserver-1, bnetserver-1, bot-chat-1, llama-gpu-1 | delete |
| (core) | configmaps | forever-env, overrides | get, patch |

The website calls `https://kubernetes.default.svc` with the projected token and CA under
`/var/run/secrets/kubernetes.io/serviceaccount` (read on every call, as the token rotates); no kubectl and no
Kubernetes client library. It cannot touch mysql, Secrets, any other ConfigMap, Deployment or StatefulSet, or
itself. The pods it may delete are named: the one pod of each StatefulSet kind-compose runs (it numbers them from
1), deleted to restart an OnDelete StatefulSet; a deployment that runs more replicas needs their names added.

## Tests

```sh
go test -race ./web/...
```

No database, SOAP, Kubernetes or Ollama is needed: the tests replace each with a fake.
