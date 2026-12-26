# ownfoil-rs

A self-hosted Nintendo Switch library and game shop, written in Rust, with a
**built-in Web UI**. Browse and manage your collection from a browser, then connect
Tinfoil, Aerofoil/CyberFoil, or Sphaira to download games.

![ownfoil-rs banner](ownfoil-rs/assets/banner.png)

## What you can do

- **Manage everything in your browser:** browse and filter your library, edit
  metadata, manage users and settings, and monitor background tasks and statistics.
- **Keep your collection organized:** scan multiple libraries, watch for new files,
  preview file organization, and clean up old updates.
- **Track what you own:** TitleDB metadata, artwork, available updates and DLC,
  missing content, and collection completeness.
- **Use Sphaira’s Ownfoil menu:** LAN discovery, catalog search and sorting, game
  details, local artwork, and installation of selected games, updates, and DLC.
- **Serve your shop:** public or private access, separate user permissions,
  encrypted Tinfoil shops, and resumable downloads.
- **Work with NSP, NSZ, XCI, and XCZ:** identify content, compress or decompress
  files, and verify signatures and hashes using your console keys.
- **Bring an existing Ownfoil setup:** compatible YAML settings, Docker volume
  layout, and database migration. GraphQL is available for integrations.

## Quick start · Docker Compose

From a checkout of this repository:

1. Copy the configuration template:

   ```sh
   cp .env.example .env
   ```

2. Edit `.env`: set `GAMES_PATH` to your library's absolute path. For direct
   access over plain HTTP, uncomment `OWNFOIL_INSECURE_ADMIN_COOKIE=true`;
   leave it unset when using HTTPS.
3. Start the server:

   ```sh
   docker compose up --build -d
   ```

4. Open **[http://localhost:8465](http://localhost:8465)**, or
   `http://<server-ip>:8465` from another device. Create your first administrator
   on the setup form, sign in, and manage your library in the Web UI. Administrative
   APIs stay locked until you sign in; the last enabled administrator cannot be deleted.
5. Open **Setup** (`/setup`) for client connection instructions. Upload your
   console keys in **Settings** when using content identification, verification,
   or conversion.

Configuration and database/cache persist in `./config` and `./data`. Keep both
when upgrading. The library is writable for uploads and organization; set
`GAMES_MOUNT_MODE=ro` in `.env` for serving only. See [.env.example](.env.example)
for port, directory, and first-start administrator options.

Rate limits use the connection IP. Clients behind the same reverse proxy share
its request allowance; forwarded IP headers do not change that allowance.

View logs with `docker compose logs -f ownfoil`; stop with `docker compose down`.

## Weekly builds and Docker images

Every Sunday at 03:17 UTC, GitHub Actions checks `main` and publishes a prerelease
such as `weekly-20261101` only when it has changed since the last successful weekly
run. The first run compares against the latest stable release. Weekly releases
include the same Linux x86-64, Windows x86-64, and macOS ARM64 archives as stable
releases, with a short internal build note. Failed runs can be retried from Actions.

Images are published to `ghcr.io/d35p4c1t0/ownfoil-rs` for Linux amd64, arm64,
ARMv7, and ARMv6:

- `weekly`: the latest successful weekly build.
- `v0.4.0` (for example): the corresponding published release.
- `latest`: GitHub's latest stable release; weekly and prerelease builds never move it.

Publishing a GitHub release builds its archives and images. The **Release** action
can also rebuild an existing version tag. Set `OWNFOIL_IMAGE` in `.env` to select
an image, for example `ghcr.io/d35p4c1t0/ownfoil-rs:weekly`. Run `docker compose pull`
followed by `docker compose up -d --no-build` to use that published image.
The **Container** action can republish an existing image tag without rebuilding,
including restoring `latest` to the current stable version.

## Sphaira native client

Use Sphaira **1.0.8 or newer**: open **Menu → Menus → Ownfoil** and choose
**Discover local servers**, or add the server address manually. Private shops need
an account with shop access. Public shops support anonymous catalog browsing.

Discovery uses **UDP 8465** on the same local network. For Docker on Linux, use
host networking so broadcast discovery reaches the server:

```sh
docker compose -f compose.yaml -f compose.discovery.yaml up --build -d
```

Host networking uses `OWNFOIL_PORT` for HTTP (default 8465). Docker Desktop and routed networks may require entering the HTTP address
manually. Manual connections work with the standard Compose setup. Discovery can
be disabled in Settings; the Sphaira client toggle controls the legacy folder
browser, independently of the native Ownfoil API.

JPEG artwork is cached in `data/media` in sizes suited to the console.
Other image formats keep their remote links.

If a configured library disappears or has no games after previously containing
some, the Library page marks it **Unavailable** for administrators. Files and
verification results stay in the database, hidden from clients until a scan
finds games again. With the watcher enabled, recovery is automatic. Remove a
path from Settings to discard its records after intentionally emptying it.

See [native client compatibility](docs/SPHAIRA.md) for protocol details and testing.

## Other ways to run

- **Native:** Rust 1.97+ and a C toolchain are required. For local HTTP access:

  ```sh
  OWNFOIL_INSECURE_ADMIN_COOKIE=true cargo run --release -p ownfoil-rs -- \
    --bind 0.0.0.0:8465 --library-folder ./library \
    --settings ./config/settings.yaml
  ```

  Open the same Web UI on port `8465`. Native data lives in `./data`.
  Omit `--bind` to set the HTTP port with `OWNFOIL_PORT`. An explicit `--bind` takes precedence.
- **ARM boards:** [builds, containers, systemd, and small-board settings](docs/ARM.md).
- **Kubernetes:** [Helm chart](chart/) and [deployment values](chart/values.yaml).

## Project status & contributing

Rust port of [Ownfoil](https://github.com/a1ex4/ownfoil), targeting v2.4.1 parity.
Full parity and validation on all supported clients are still in progress. See
[roadmap](ROADMAP.md), [known differences](ownfoil-rs/PARITY_NOTES.md), and
[validation results](ownfoil-rs/VALIDATION.md).

Before submitting a change:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
```

Optional: `./scripts/setup-hooks.sh` enables repository pre-push checks.

## License & credits

Based on Ownfoil by [a1ex4](https://github.com/a1ex4/ownfoil). See the
[project license](ownfoil-rs/LICENSE) and [third-party notices](ownfoil-rs/third_party/README.md).
