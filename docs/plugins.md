# Provider plugins

A plugin adds a row to limits-tui without rebuilding it: a folder holding a description file and a program that
prints one JSON reply each time limits-tui asks it for usage. A plugin whose `id` is a built-in provider's
(`claude`, `codex`, `devin`) takes that provider's row; the others follow the built-in rows, sorted by folder name.

## Try the demo

```sh
mkdir -p ~/.config/limits-tui/plugins
cp -R examples/plugins/demo ~/.config/limits-tui/plugins/
chmod 755 ~/.config/limits-tui/plugins/demo ~/.config/limits-tui/plugins/demo/fetch
limits-tui --once
```

The last line is the demo's: `demo: 5h=40% (resets <time>) plan=demo`.

## Where plugins live

`$LIMITS_TUI_PLUGIN_DIR` if it is set (an absolute path), else `$XDG_CONFIG_HOME/limits-tui/plugins`, else
`~/.config/limits-tui/plugins`. Each folder in it is one plugin:

```text
plugins/<folder>/plugin.json
plugins/<folder>/<exe>
```

limits-tui runs a plugin only if the plugin directory, the plugin's folder, `plugin.json` and the program, each
with its symlinks resolved, and every folder above them up to `/`, are owned by you or root and not writable by
group or others (a sticky folder like `/tmp` is fine), and the program is executable. The program is checked again
before each fetch, within its `timeout_secs`, and a fetch fails if it no longer passes or its path now leads to another file. A plugin that fails a check, has an invalid `plugin.json` or shares its `id` with another plugin is
skipped; `limits-tui --once` names each one on stderr (`plugin <folder>: <reason>`). At most 16 plugins load.

## plugin.json

Read without running anything, so `--help` and the start never run plugin code.

```json
{ "protocol": 1, "id": "acme", "name": "Acme", "icon": "◆", "rgb": [255, 128, 0], "exe": "fetch",
  "timeout_secs": 10, "poll_secs": 300, "stale_after_secs": null, "no_data_hint": null, "env_vars": ["ACME_TOKEN"] }
```

| Field | Required | Meaning |
| --- | --- | --- |
| `protocol` | yes | `1` |
| `id` | yes | 1-16 of `a-z`, `0-9`, `-`; starts the `--once` line |
| `name` | yes | the row's name, 1-8 characters |
| `icon` | yes | one character |
| `rgb` | yes | the icon's color, three integers 0-255 |
| `exe` | yes | the program: a file name in the plugin's folder (no `/`) |
| `timeout_secs` | no | how long a fetch may take, 0.1-300 (default 10) |
| `poll_secs` | no | longest wait between fetches, 15-86400 (default 300) |
| `stale_after_secs` | no | dim data whose `fetched_at` is older than this; without it, data dims while the last fetch failed |
| `no_data_hint` | no | shown instead of "no data" before any data came, up to 40 characters |
| `env_vars` | no | up to 8 variable names the plugin reads, listed by `--help` |

Text fields may not hold control characters. Other fields are ignored.

## Fetching

limits-tui runs `<exe> fetch` in `/`, with stdin and stderr closed, the rest of its environment (`PATH` without
relative entries), and its own process group. At `timeout_secs` the whole group is killed and the row shows
"timeout". The program prints one JSON object on stdout, up to 32 KiB, and exits; anything longer is refused. Either data:

```json
{"protocol":1,"ok":{"windows":[{"label":"5h","used_percent":42.5,"resets_at":1765000000}],
                    "plan":"pro","overage_micros":null,"fetched_at":1765000000}}
```

| Field | Meaning |
| --- | --- |
| `windows` | up to 8: `label` (1-4 characters), `used_percent` (clamped to 0-100), `resets_at` (Unix seconds) |
| `plan` | optional, up to 16 characters |
| `overage_micros` | optional, money over the plan in millionths of a dollar |
| `fetched_at` | optional, Unix seconds the data is from (default: now) |

or an error:

```json
{"protocol":1,"error":{"code":"not_signed_in","detail":"run acme login"}}
```

`code` is one of `not_signed_in`, `missing`, `no_quota`, `timeout`, `no_data`, `failed`; any other code
counts as `failed`. `detail` is optional text and shows in `--once`.

A reply that isn't valid by these rules shows as "unavailable", and `ok` without windows as "no quota". A missing or
`null` optional field is not an error.
