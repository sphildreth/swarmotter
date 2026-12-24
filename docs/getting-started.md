# Getting Started

## Build

```bash
git clone https://github.com/sphildreth/swarmotter.git
cd swarmotter
cargo build --release
```

The daemon binary is:

```bash
./target/release/swarmotterd
```

## Upgrading from 1.x to v2.0.0

`v2.0.0` changes an omitted `[network]` table from implicit disabled
containment to strict containment without a configured path, which fails
startup validation. Before upgrading an existing installation, configure the
strict interface, source address, or namespace that torrent traffic must use.
Set `mode = "disabled"` explicitly only for local development or when a
separate boundary such as the supplied Gluetun shared namespace provides
fail-closed containment. Validate the migrated file with
`swarmotterd --check-config --config PATH` before restarting the service.

## Create a config file

Create directories for downloads and incomplete data:

```bash
mkdir -p ~/.config/swarmotter
mkdir -p ~/Downloads/swarmotter/downloads ~/Downloads/swarmotter/incomplete
```

Minimal local-only configuration. SwarmOtter's default containment posture is
`strict`, which requires an explicit network path so torrent traffic can never
silently fall back to the default route. For a local development run you must
either bind to a specific interface/source or explicitly acknowledge disabled
containment.

Strict configuration bound to a specific interface (recommended for any real
torrent traffic):

```toml
[api]
bind_address = "127.0.0.1:9091"

[storage]
download_dir = "/home/YOU/Downloads/swarmotter/downloads"
incomplete_dir = "/home/YOU/Downloads/swarmotter/incomplete"

[network]
mode = "strict"
required_interface = "tun0"
required_source_ipv4 = "10.8.0.2"
allow_ipv6 = false
fail_closed = true

[torrent]
listen_port = 51413
allow_ipv6 = true
utp_enabled = true
utp_prefer_tcp = true
encryption_mode = "preferred"
```

> **Warning:** `[network] mode = "disabled"` is available only for local
> development or a separately enforced boundary such as the supplied Gluetun
> shared-network-namespace deployment. It must never be inferred from a missing
> file/table, platform, bind failure, or unavailable interface. See ADR-0051.

For a quick loopback-only test with no torrent traffic containment, you may set
`mode = "disabled"` explicitly. An omitted `[network]` table no longer selects
disabled mode: it produces strict mode without a path and fails startup with
`invalid_config`.

With this layout, active downloads write partial data under `incomplete`.
Completed torrents move to `downloads` only after all pieces verify.

Save it as:

```text
~/.config/swarmotter/config.toml
```

Then start:

```bash
./target/release/swarmotterd --config ~/.config/swarmotter/config.toml
```

Open:

```text
http://127.0.0.1:9091/
```

## Script with swarmotterctl

Release tarballs and packages include `swarmotterctl`. Point it at the daemon and
use a token file for authenticated remote access:

```bash
export SWARMOTTER_API_URL=http://127.0.0.1:9091
swarmotterctl list
swarmotterctl --json list --state downloading | jq '.data.rows'
```

For remote HTTPS, set `SWARMOTTER_API_TOKEN_FILE` to a `0600` file and use the
daemon's certificate-valid endpoint. See [CLI Reference](cli.md) for commands,
JSON schema, exit codes, and scripting examples.

## Add content

Use the Web UI to add a magnet link, choose a `.torrent` file, or drag a
`.torrent` file anywhere onto the app window. The same operation is available
through the API:

```bash
curl -X POST http://127.0.0.1:9091/api/v1/torrents/file \
  --data-binary @example.torrent \
  -H 'Content-Type: application/x-bittorrent'
```

## Clean up safely with trash

Configure a trash root outside your payload roots:

```toml
[trash]
path = "/home/YOU/Downloads/swarmotter-trash"

[[trash.retention]]
name = "old-paused"
label = "cleanup"
states = ["paused"]
min_age_seconds = 604800
```

In the Watch view, choose whole torrents or stale partials, select a retention
rule or enter torrent hashes, and click **Preview**. The preview lists exact
paths and explains every rule/blocker without changing files or queue state.
**Apply Eligible** revalidates ownership, roots, symlinks, and shared payloads
before moving data. Ready trash entries can be restored without overwriting or
purged explicitly. Interrupted moves appear as incomplete staging entries and
are never presented as restorable.

## Inspect, share, and export torrents

Torrent Details shows any source comment, creator, creation date, and encoding.
Use **Copy Magnet** to copy a deterministic full-identity magnet; choose the
tracker policy in the same control row, and confirm private-tracker inclusion
when prompted. Use **Export .torrent** for the exact original document. The
torrent list's **Export Metainfo** action creates a tar archive for selected
torrents; its `manifest.json` marks each item as included or unavailable and is
the authoritative list of which originals existed. Magnet-only and older
records without a retained original are never reconstructed.

The **Operator annotation** field is separate from the source comment and does
not change the torrent identity or exported bytes.

## Create and seed a torrent

Create metainfo from a file or directory inside a configured storage root using
the Add view or:

```bash
curl -X POST http://127.0.0.1:9091/api/v1/torrents/create \
  -H 'Content-Type: application/json' \
  -d '{"source":"/home/YOU/Downloads/swarmotter/downloads/release","format":"hybrid","seed":true}'
```

The response contains `metainfo_hex`, the exact `.torrent` export bytes. The Web
UI offers a direct download. `seed: true` registers the torrent and starts
seeding from the verified source data. Use `"format":"v1"`, `"v2"`, or
`"hybrid"`; BEP 52 formats require a power-of-two piece length. Trackers and
webseeds are inserted only when supplied. Out-of-root paths, symlinks, and
sources that change during hashing are rejected.

## Subscribe to RSS feeds

RSS feeds are optional user-configured intake. SwarmOtter fetches feeds and
torrent attachments through the contained torrent network path, so strict
containment must already be healthy. Add a subscription in the Watch view or
through the native API:

```toml
[rss]
# Defaults to <state file>.rss.sqlite. Back up this database with the state file.
# history_file = "/home/YOU/.local/state/swarmotter/rss-history.sqlite"

[[rss.subscriptions]]
id = "distro-isos"
name = "Distribution releases"
url = "https://distributor.example/feed.xml"
enabled = true
poll_interval_seconds = 900
start_behavior = "paused"
import_mode = "new_only"   # or "current_matches"

[[rss.subscriptions.rules.include]]
title = "*ISO*"
category = "*linux*"

[[rss.subscriptions.rules.exclude]]
title = "*live*"
```

The first successful poll establishes the baseline in `new_only` mode, so
existing listings are recorded without being added. Use **Preview feed** in the
Watch view or `GET /api/v1/rss/{id}/preview` to see each listing's proposed
action and reason before intake. To import existing matches explicitly, choose
`current_matches`, click **Import current**, or call:

```bash
curl -X POST http://127.0.0.1:9091/api/v1/rss/distro-isos/poll?import_current=true
```

Add the configured API token header when `api.require_auth = true`. RSS status
redacts feed credentials. The dedicated history database records per-feed
listings, decisions, retries, and verified completions; keep it with the main
state file when backing up or restoring. See
[Configuration](configuration.md#rss), [Web UI](web-ui.md#rss-subscriptions),
and [API Reference](api.md#rss-subscriptions).

## LAN access

To reach the Web UI from another machine on your LAN, bind the control plane to
all IPv4 addresses. Authentication is strongly recommended:

```toml
[api]
bind_address = "0.0.0.0:9091"
require_auth = true
auth_token = "replace-with-a-long-random-token"
```

On a network that is deliberately the control-plane trust boundary, set
`require_auth = false` and omit `auth_token`. The Web UI then works without a
token prompt, but every client that can reach the listener can control
SwarmOtter.

API clients can authenticate with either:

```text
Authorization: Bearer <token>
```

or:

```text
X-SwarmOtter-Auth: <token>
```

## Optional Transmission-compatible endpoint

SwarmOtter can expose an optional compatibility endpoint at
`/transmission/rpc` for existing Transmission-style clients and scripts when
`compatibility.transmission.enabled = true`.

The endpoint accepts header-only `GET` session negotiation used by clients such
as Prowlarr; RPC methods continue to use `POST`.

```toml
[compatibility.transmission]
enabled = true
```

Auth mapping uses the same API token flow as the native API:

- `Authorization` and `X-SwarmOtter-Auth` are accepted by the daemon.
- If a client uses HTTP Basic auth, the username is ignored and the password must
  equal `api.auth_token`.

### Prowlarr 2.3.x

SwarmOtter's Transmission adapter has been successfully interoperability-tested
with Prowlarr 2.3.x. Configure Prowlarr's Transmission download client with:

- URL base: `/transmission/`
- Host and port: the SwarmOtter control-plane listener (port `9091` by default)
- SSL: enable only when the listener or its reverse proxy serves HTTPS
- Username: any nonempty value when authentication is required
- Password: the configured `api.auth_token`

The validated flow covers Basic authentication, Transmission session
negotiation, the client-version check, and listing existing torrents.

The adapter supports `torrent-add` for:

- magnet links via `filename`
- base64-encoded `.torrent` metadata via `metainfo`

It also supports common Transmission session, torrent lifecycle, queue, and
helper calls. Mutating calls map to native SwarmOtter operations; for example,
`torrent-remove` with `delete-local-data` / `delete_local_data` can delete
payload data.

Remote HTTP/HTTPS torrent URL fetching is not supported through this endpoint.

Storage directories are server configuration for this adapter by default.
`torrent-add` ignores client `download-dir` / `download_dir` fields,
`session-set` ignores `download_dir`, and `location` fields in `torrent-set` or
`torrent-set-location` are ignored. Set
`compatibility.transmission.allow_download_dir_override = true` to honor those
fields explicitly.

## Optional qBittorrent-compatible endpoint

SwarmOtter can also expose an optional qBittorrent-compatible endpoint at
`/api/v2` when enabled:

```toml
[compatibility.qbittorrent]
enabled = true
```

Use the same API auth token to protect the endpoint as you do for native API:

```toml
[api]
require_auth = true
auth_token = "replace-with-a-long-random-token"
```

Authentication is supported through:

- Bearer token via `Authorization: Bearer <token>` (and
  `X-SwarmOtter-Auth`).
- qBittorrent-style SID cookie flow:

```bash
curl -i -X POST \
  http://127.0.0.1:9091/api/v2/auth/login \
  --data "username=swarmotter&password=replace-with-a-long-random-token"
```

Use the returned `SID` cookie for subsequent `/api/v2` requests.

For automation, the shim currently documents and supports:

- `GET /api/v2/app/version`
- `GET /api/v2/app/webapiVersion`
- `GET /api/v2/torrents/info`
- `POST /api/v2/torrents/add`
- `POST /api/v2/torrents/delete`
- `POST /api/v2/torrents/pause`
- `POST /api/v2/torrents/resume`
- `POST /api/v2/torrents/start`
- `POST /api/v2/torrents/stop`
- `POST /api/v2/torrents/setCategory`

The shim is opt-in by design, keeps the native API as the source of truth, and
does not expose indexer/search/discovery compatibility endpoints.
