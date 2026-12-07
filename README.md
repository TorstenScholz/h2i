# h2i
**Homematic to InfluxDB** – pulls the current values of your Homematic devices from the CCU via the XML-API add-on and writes them into InfluxDB (1.x, 2.x or 3.x).

Since version 2.0 h2i is a single static binary written in Rust. It needs no other tools on the system. The shell version is kept in `legacy/` and under the tag `v1.2.2`.

## Features
* One run takes well under a second for a typical installation (the CCU's response time dominates).
* Devices are selected by name, so re-paired devices keep working.
* One InfluxDB point per device with typed fields (`temp`, `set_temp`, `valve`, `lowbat`, …).
* Tags derived from the device name, e.g. `HKT-1OG-Office` → `kind=HKT`, `floor=1OG`, `room=Office`.
* A missing device is reported as a warning and does not stop the run. Errors from CCU or InfluxDB give a non-zero exit code.
* Built-in setup: installs the binary, writes a config listing all CCU devices and adds a cron entry.

## Requirements
* Homematic CCU with the add-on **XML-API**.
* InfluxDB 1.x, 2.x or 3.x (Core or Enterprise).
* Linux x86_64 (other platforms: build from source).

## Install
1. Download `h2i-x86_64-linux` from the [releases](https://github.com/TorstenScholz/h2i/releases), or build it yourself (see below).
2. Run the setup as root:
   ```
   chmod +x h2i-x86_64-linux
   sudo ./h2i-x86_64-linux setup
   ```
   The setup asks for the address of the CCU and then
   1. creates the system user `h2i` (no login, no home directory),
   2. copies the binary to `/usr/local/bin/h2i`,
   3. writes `/etc/h2i/h2i.toml` (owner `root:h2i`, mode 640) with **all devices of your CCU, commented out**,
   4. writes `/etc/cron.d/h2i` with a **commented out** entry that runs every minute as user `h2i`.
3. Edit `/etc/h2i/h2i.toml`: set up the InfluxDB section and uncomment the devices you want.
4. Test: `sudo -u h2i h2i pull --dry-run`
5. Activate the line in `/etc/cron.d/h2i`.

`h2i pull` checks on every interactive call whether binary, config and cron entry are installed, and offers the setup if something is missing. Use `--no-setup` to skip the check. `get-devices`, `setup` and `version` never check, and calls from cron are never interactive.

## Use
<pre>
Usage: h2i [OPTIONS] &lt;COMMAND&gt;

Commands:
  pull, -p, --pull                Pull values of the enabled devices and write them to InfluxDB
  get-devices, -g, --get-devices  List all devices available on the CCU
  setup, --setup                  Install binary, config and cron entry
  version                         Print version

Options:
  -c, --config &lt;FILE&gt;      Config file [default: /etc/h2i/h2i.toml]
      --ccu &lt;ADDRESS&gt;      CCU host name, IP or URL of statelist.cgi (overrides the config)
      --no-setup           Don't check the installation, never offer the setup

pull:
  -n, --dry-run            Print the line protocol instead of writing it (alias: --debug)
  -v, --verbose            Print a summary

get-devices:
  -a, --all                Also show all datapoints of every device
</pre>

`h2i --get-devices` shows all devices with ise_id, serial, whether they are enabled and their current values. It works without a config: `h2i --get-devices --ccu homematic`.

## Configuration
The config file is TOML. The setup writes a commented default; the main sections:

| Section | Purpose |
|---|---|
| `[ccu]` | `url` of statelist.cgi, `name` (stored as tag `ccu`), `timeout`, `duty_cycle` (true/false), `rpc_ports` (default `[2001, 2010]`) |
| `[influxdb]` | `version` 1, 2 or 3, `url`, `measurement`; v1: `database`, `retention_policy`, `username`, `password`; v2: `org`, `bucket`, `token`; v3: `database`, `token` |
| `[tags]` | `pattern`: regular expression on the device name, named groups become tags |
| `[datapoints]` | CCU datapoint type → InfluxDB field and type, e.g. `ACTUAL_TEMPERATURE = { field = "temp", type = "float" }` |
| `[devices]` | `enabled`: list of device names to pull |

If a device has several datapoints mapped to the same field, the first one wins. Datapoints not listed in `[datapoints]` are ignored.

### InfluxDB versions
| Version | Endpoint | Authentication |
|---|---|---|
| 1 | `/write?db=…` | `username` / `password` (optional, HTTP basic authentication) |
| 2 | `/api/v2/write?org=…&bucket=…` | `token` (`Authorization: Token …`) |
| 3 | `/api/v3/write_lp?db=…` | `token` (`Authorization: Bearer …`) |

Example for InfluxDB 3 (Core or Enterprise, default port 8181):
<pre>
[influxdb]
version = 3
url = "http://localhost:8181"
database = "homematic"
token = "apiv3_..."
</pre>
Create the token with `influxdb3 create token --admin` (or a token with write permission on the database). InfluxDB 3 creates the database on the first write.

The default ports differ: 8086 for InfluxDB 1.x and 2.x, 8181 for InfluxDB 3. The generated config uses 8086, so change the port when you switch to `version = 3`. If the port does not match the version, the error message says so.

## Data in InfluxDB
One point per device and run:
<pre>
homematic,ccu=ccu1,device=HKT-1OG-Office,floor=1OG,kind=HKT,room=Office,serial=LEQ1200379 unreach=0i,lowbat=0i,battery_v=2.7,valve=0,temp=17.1,set_temp=12 1796499210
</pre>

### Duty cycle
Radio devices may only transmit for a limited share of time. With `duty_cycle = true` in `[ccu]` (default in new configs) h2i also asks the interface processes of the CCU via XML-RPC (`listBidcosInterfaces`, port 2001 for BidCos-RF and 2010 for HmIP-RF) and writes one point per radio interface into the measurement `<measurement>_ccu`:
<pre>
homematic_ccu,address=NEQ0230214,ccu=ccu1,interface=BidCos-RF,type=CCU2 duty_cycle=10i,connected=1i 1796499210
</pre>
`duty_cycle` is the used share of the allowed transmission time in percent; at 100 % the CCU stops sending. If an interface cannot be read, h2i logs a warning and still writes the device values. `rpc_ports` lists the ports to ask; remove the one your CCU does not have. A CCU without HmIP only needs `[2001]`. `h2i --get-devices` also shows the duty cycle.

Devices report whether they have reached their own limit in the datapoint `DUTYCYCLE` (BidCos) or `DUTY_CYCLE` (HmIP), written as field `duty_cycle_limit` (0 or 1).

Setting up the database for InfluxDB 1.x (2.x: create a bucket, 3.x: created automatically):

`curl --user admin:password -XPOST 'http://localhost:8086/query' --data-urlencode 'q=CREATE DATABASE "homematic"'`

## Visualisation
In Grafana one query shows a value for all rooms:

`SELECT mean("temp") FROM "homematic" WHERE "kind" = 'HKT' AND $timeFilter GROUP BY time($__interval), "floor", "room" fill(null)`

![h2i grafana query mit group by option](doc/h2i_grafana_query.png)

The screenshot still shows the data layout of version 1.x.

## Build
<pre>
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
</pre>
The binary is `target/x86_64-unknown-linux-musl/release/h2i`. Pushing a tag `v*` builds a release on GitHub (`.github/workflows/release.yml`).

## Tests
`cargo test` runs unit tests and end-to-end tests (`tests/cli.rs`). The end-to-end tests start the binary against a fake CCU and a fake InfluxDB on localhost; they need no network and install nothing (the setup is tested with a temporary install root).

## Security
* Data from the CCU is treated as untrusted: device names are escaped for line protocol (including backslashes and control characters), written into the config only as escaped TOML strings, and printed to terminal and log without control characters.
* The XML parser does not resolve external entities or DTD entities (no XXE, no entity expansion). Downloads are limited to 64 MiB (XML-RPC: 1 MiB), all requests have a timeout, and cut-off answers are rejected.
* Credentials are only sent in the `Authorization` header, never in the URL. URLs in messages are shown without user name and password. Writes to InfluxDB do not follow redirects.
* The config is created with mode 640 (`root:h2i`); h2i warns if a config with credentials is readable by all users.
* The cron job runs as the unprivileged system user `h2i`.
* The setup creates files with `O_EXCL` and replaces the binary by rename, so planted symlinks are not followed.
* This build has no TLS support: use it only in a trusted network (CCU and InfluxDB on the LAN or localhost).

## Migrating from 1.x
* The measurement is now `homematic` instead of `homematic=ccu1`, with one field per value instead of `value` plus tag `type`. Old data stays in the old measurement; Grafana queries need to be adapted.
* Devices are configured by name instead of ise_id. `h2i --get-devices` lists them.
* Settings move from the script into `/etc/h2i/h2i.toml`.

## Changelog
2.1.0
* Duty cycle of the radio interfaces via XML-RPC (`duty_cycle`, `rpc_ports` in `[ccu]`), written to the measurement `<measurement>_ccu` and shown by `get-devices`.
* New default datapoints `DUTYCYCLE` and `DUTY_CYCLE` (field `duty_cycle_limit`).
* Fix: a cut-off state list is now an error; before, the missing devices were only reported one by one as "not found".
* Configs of 2.0.x keep working unchanged (duty cycle off). To enable it, add `duty_cycle = true` under `[ccu]` and the two datapoint lines under `[datapoints]`.

2.0.0
* Rewrite in Rust: a single static binary, no xmllint/curl/awk/sed needed.
* The state list is parsed once per run (1.x started xmllint about eight times per value).
* New data layout: one point per device, typed fields, tags from the device name.
* Devices are selected by name; missing devices only cause a warning.
* Config file `/etc/h2i/h2i.toml`, InfluxDB 1.x, 2.x and 3.x (token authentication for 2.x and 3.x).
* New: `get-devices`, `setup`, `--dry-run`.
* Setup creates the system user `h2i`; the cron job no longer runs as root.
* Default database `homematic`.

1.2.2
* Add settings section.
* Update README with install an use info.

1.2.1
* Check if connection to ccu can be made and give error message if not.
* Clean up staelist on program finish.
* Silend run of curl und xmllint.

1.2.0
* Check enviroment for needed programs and give sugesstions on how to install them.

1.1.0
* Better code documentation.

1.0.0
* Initial Version with basic feature set.

## Authors
Torsten Scholz (exolon)

## Licence
GNU GPLv3, see [LICENSE](LICENSE).

## Disclaimer
You use this project at your own risk. This is not a solution that should be used in productive environments, but this code and guide could give you a quick start for your own experiments.
