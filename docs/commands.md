# mcv Command Reference Manual

All commands operate inside an instance directory (commands depending on `mcv.toml` such as `mcv run`), unless specified otherwise.
Query commands support `--json` structured output with english keys. Exit codes: `0` for success, non-zero for failures.

---

## Global Options

| Option | Description |
|---|---|
| `--help` / `-h` | Show help manual |
| `--version` / `-V` | Show version |
| `--json` | Output in JSON format (query commands), keeps raw data values |

---

## mcv init

Create a new instance in the current directory.

```bash
mcv init [--name <name>] [--mc <version>] [--loader <none|fabric|forge|quilt|neoforge>] [--loader-version <version>]
```

Behavior:

- Exits with an error if `mcv.toml` already exists (does not overwrite).
- Generates `mcv.toml`: `minecraft` defaults to `latest-release`, `loader` defaults to `none`. Use `--loader-version` with `--loader` to pin an exact non-vanilla build.
- Does not download any files. Prepare runtimes with `mcv install` and synchronize locked mods with `mcv sync`.

Examples:

```bash
mcv init --name "My Modpack" --mc 1.21.1 --loader fabric
```

---

## mcv install

Download Minecraft game version into global cache (versions + client jar + libraries + assets index).

```bash
mcv install <version> [--type <release|snapshot>] [--loader <none|fabric|forge|quilt|neoforge>] [--loader-version <version>] [--assets]
mcv install <pack-path|url>
```

Version arguments:

- Concrete version: `1.21.1`, `1.20.4`
- Keywords: `latest-release`, `latest-snapshot`
- Ranges: `26.x` (matches latest matching release)
- Modpack file or URL: `.mrpack`, CurseForge `.zip`, or an authorized HTTPS archive download URL

Behavior:

- Reads `version_manifest_v2.json` -> downloads version JSON -> parallel downloads client jar and all libraries (verified with SHA-1, skips if already present and valid).
- Downloads the assets index; use `--assets` to prepare the complete sound and texture store before launch.
- `--loader` selects a client runtime; `--loader-version` pins its exact compatible loader build. For a modpack import, the manifest is authoritative. Prepare the runtime separately.
- This command installs files without initiating account authentication or launching the game.

Examples:

```bash
mcv install 1.21.1 --assets
mcv install 1.20.1 --loader quilt --loader-version 0.28.1 --assets
mcv install ./origins-modpack.mrpack
```

---

## mcv search

Search mods on Modrinth interactively with fzf-style two-pane TUI and install directly.

```bash
mcv search [query] [--limit <n>] [--loader <loader>] [--mc <version>] [--plain] [--json]
```

Options:

- `[query]`: Search keyword (empty to browse popular optimization/utility mods).
- `--limit`: Maximum number of results to fetch (default `20`).
- `--loader`: Override loader filter (defaults to current instance `loader`).
- `--mc`: Override Minecraft version filter (defaults to current instance `minecraft`).
- `--plain`: Output results as plain text list instead of launching TUI.
- `--json` prints only the search results on stdout. Marked projects remain in the preview when you change the query.

The TUI shows the result list on the left, the highlighted mod's details on the top right, and a
live dependency tree on the bottom right. The tree follows the highlighted mod; once mods are
marked with `[Space]` it becomes the install plan for the whole selection, listing every
dependency that would be pulled in and flagging the ones already installed (`✓ installed`),
already picked (`✚ also selected`), optional (`○ optional`) or incompatible (`✗`). Dependencies
are fetched in the background, so the tree fills in without blocking input.

Interactive TUI Controls:

- `[↑ / ↓ / j / k]`: Navigate results list.
- `[Space]`: Mark/unmark the highlighted mod for installation. The footer counts the selection
  and the right pane previews everything that will be installed.
- `[Enter]`: Install every marked mod (or just the highlighted one when nothing is marked) into
  the current instance / Submit search query (in input mode).
- `[/]`: Focus search bar to type a new query.
- `[Tab]`: Switch focus between search bar and results list.
- `[Esc / q]`: Exit.

Examples:

```bash
mcv search
mcv search sodium
mcv search shaders --plain
mcv search "" --loader fabric --mc 1.21.1
```

---

## mcv add

Add mod, resource pack, shader pack, or local jar file to instance.

```bash
mcv add <slug|local_path> [--type <mod|resourcepack|shader>] [--no-deps] [--no-save] [--no-fetch]
```

- `<slug>`: Modrinth project slug (e.g. `sodium`). A project key from another registry carries its prefix (`cf:238222`); in `mcv.toml` such a key needs quoting (`"cf:jei" = "*"`), because TOML bare keys cannot hold a colon.
- A local JAR is installed under its own filename. A conflicting destination stops the operation before replacement. If identical bytes are already installed, they are reused.
- If registry lookup identifies the local JAR, its exact version enters the dependency graph. A lookup failure or no match leaves it recorded as a local file.
- `--no-fetch` skips both registry and Minecraft version lookups for a local file. An unresolved Minecraft selector still needs `mcv lock` before `sync --locked`. For a registry project this option skips downloading candidate JARs for analysis.
- `--type`: Target type: `mod` (default), `resourcepack`, `shader`.
- `--no-deps` skips recursive resolution for the addition and preserves dependencies of existing declarations.
- `--no-save`: Download and lock only without writing to `mcv.toml [dependencies]`.

For registry projects the command follows these steps.

1. Queries the selected registry for the loader and Minecraft version.
2. Matches target version range, selecting primary artifact.
3. Recursively resolves `required` dependencies with project ID deduplication.
4. Concurrently downloads files with SHA-1 verification.
5. Cleans up older jar files of the same mod if replacing/upgrading.
6. Writes declared dependency to `mcv.toml` and updates `mcv.lock`.

Examples:

```bash
mcv add sodium
mcv add fabric-api --no-deps
mcv add ./my-custom-mod.jar
mcv add iris --type shader
```

### Where a project comes from

A dependency key names its registry. A bare key (`sodium`, `AANobbMI`) is Modrinth, and anything
else carries a prefix — CurseForge is `cf:<id>` or `cf:<slug>`:

```bash
mcv add cf:jei                      # by slug, or cf:238222 by id
```

```toml
[dependencies]
"cf:jei" = "*"                      # quoted: TOML bare keys cannot hold a colon
sodium = "*"
```

CurseForge reads through the route selected by `mcv config set curseforge-source <auto|official|mcim>`.

- **Official:** use your authorized key via `CURSEFORGE_API_KEY` or `mcv config set curseforge-key <key>`. Keys are not included in locks or printed by configuration commands.
- **MCIM:** the no-key route is implemented and selected by `auto` when no key is configured. Live requests remain disabled pending required integration registration; an authorized official key is needed for CurseForge downloads in this version.
- `mcv doctor` reports the selected source and access limitations.

CurseForge download requests validate the registry identity, permitted URL and checksum; a key is only sent to the official API and the exact authorized HTTPS CDN. A refusal is an error, not a reason to rewrite the download host or switch to another source. The configured key is removed from game and installer subprocess environments.

CurseForge does not publish a conventional version number for every file, so requirements are matched against its display name. Restricted distribution or unavailable file metadata limits what a resolution can install.

---

## mcv remove

Remove a mod from the instance.

```bash
mcv remove <project|filename|relative-path>
```

Behavior:

- Use a Modrinth slug or ID, a qualified key such as `cf:jei` or `cf:238222`, a unique filename, or an exact path such as `mods/nested/example.jar`.
- Ambiguous matches and files required by retained projects are refused. The command removes the chosen file and newly orphaned dependencies together with the corresponding declaration and lock changes.

---

## mcv lock

Resolve dependencies for the instance target and generate or refresh `mcv.lock`.

```bash
mcv lock [--check] [--upgrade] [--upgrade-package <slug>] [--prerelease <if-necessary|allow|disallow>] [--exclude-newer <YYYY-MM-DD>] [--force] [--no-fetch]
```

Behavior:

- Solves the declared dependencies against the instance target from `mcv.toml` and writes `mcv.lock` with exact versions, SHA-1s, dependency edges and the `[solve]` inputs.
- **Minimum change**: a version the lock already pinned is kept unless the target or a declared requirement excludes it. Only `--upgrade` / `--upgrade-package` move versions (they are inputs to the resolver, so the report still shows `~ old -> new` against the real lock). Upgrades stay within declared requirements.
- **Version requirements**: `*` accepts any compatible version; a numeric value such as `7.0` matches the numeric version prefix. To pin a complete version string, use `=7.0.2` or the exact nonnumeric spelling, for example `7.0.2-hotfix-fabric`. If no compatible version satisfies a declared requirement, locking reports a blocker and leaves the existing lock unchanged unless `--force` is given.
- `--check`: offline. Answers whether `mcv.lock` still matches `mcv.toml`; a newly released mod version does **not** make it stale. Reports one of `current` / `stale` / `unverifiable` (`--json`), exits non-zero unless current, and cannot be combined with `--upgrade*`. The lock records the routes it was solved through (`[solve] routes`), and `--check` warns — without failing — when this install reads through different ones, because a mirror's freshness is not the registry's.
- `--prerelease`: uv-style policy — `if-necessary` (default: prefer a release, fall back to a prerelease with a warning), `allow` (newest wins, prereleases included), `disallow` (only prereleases available is an error).
- `--exclude-newer`: uv's flag. Versions published after the cutoff (day granularity) are treated as if they did not exist, so a resolution can be reproduced later; it is recorded in `[solve]` and a different cutoff is a different solve input.
- `--force`: write the resolvable subset even when blockers remain. Without it, blockers are reported as a `Because …` derivation and `mcv.lock` is left untouched.
- Entries nothing declares (local files, `--no-save` adds, modpack installs) are carried over, and files the new lock supersedes are recorded so `mcv sync` removes them.
- For versions whose jar is already on disk, the resolution also reads what those bytes declare: the registry's version-less "requires" becomes the range the mod actually asks for, and dependencies the registry was never told about are followed. A dependency the jar declares on a module bundled inside another jar is checked by presence, because its version and the bundle's version are unrelated numbers.
- Required version ranges constrain candidate selection for direct and transitive dependencies. For shared dependencies the resolver tries alternative parent versions within a five-attempt limit. A failed search within that budget does not prove every combination impossible.
- The resolver can fetch up to 12 candidate JARs or 64 MB per run. `--no-fetch` uses cached facts without fetching candidate JARs. A warning identifies versions whose metadata remains unknown. Files are checked against the locked SHA-1 before their contents are associated with cached facts.
- For `latest-release`, `latest-snapshot` and series such as `1.21.x`, `[solve].minecraft_spec` records the selector and `[minecraft].id` holds its concrete result. A matching selector reuses that result. Run `mcv lock` after changing a selector or upgrading an older selector lock without this field. Series match full version components and default to releases.

---

## mcv pin

Declare which Minecraft version and loader this instance runs (uv's `python pin`).

```bash
mcv pin <mc> [--loader <none|fabric|forge|quilt|neoforge>] [--lock] [--dry-run] [--prerelease <if-necessary|allow|disallow>] [--exclude-newer <YYYY-MM-DD>]
```

Behavior:

- A changed target is written to `mcv.toml` with backups of existing metadata in `.bak` files. Selectors are resolved against the version manifest. Pinning the same concrete version and loader preserves the exact loader build and existing backups.
- With `--lock`, resolution must succeed before either file is published.
- `--dry-run`: solves against the new target and prints the report — who moves, who cannot follow, why, and what to remove — writing nothing. Exits non-zero when blockers exist.
- A changed declaration without `--lock` may leave the lock out of date. Use `mcv lock --check` to check consistency.

---

## mcv sync

Synchronize and complete missing or corrupted instance files against `mcv.lock`.

```bash
mcv sync [--dry-run] [--locked]
```

Options:

- `--dry-run`: list what would be downloaded and deleted, touching nothing.
- `--locked`: refuse to run when `mcv.lock` no longer matches `mcv.toml` (offline check).
- A missing or damaged file without a repair source, a failed removal or an unfinished transaction stops synchronization. A failed removal leaves the pending paths in the lock for retry.

---

## mcv tree

Display the dependency tree of the instance (similar to `cargo tree`).

```bash
mcv tree [--invert] [--depth <n>] [--no-dedupe] [--json]
```

Options:

- `--invert` / `-i`: Invert tree to show what depends on what (inverse dependency tree).
- `--depth` / `-d <n>`: Maximum display depth.
- `--no-dedupe`: Do not deduplicate repeated dependency nodes (by default repeated branches are collapsed with `(*)`).
- `--json`: Output full tree in structured JSON format.

Examples:

```bash
mcv tree
mcv tree --depth 2
mcv tree -i
```

---

## mcv run

Launch Minecraft game client. Both online and offline launch are currently unavailable until mcv has an approved Minecraft authentication application and verified entitlement flow. Preparing the runtime with `mcv install <version> --assets` remains available without logging in.

```bash
mcv run [--offline] [--account <name>] [--username <name>] [--log-level <LEVEL>]
```

Options:

- `--offline`: Reserved for authorized offline play; currently disabled.
- `--account`: Use specified account name (from `mcv accounts`). Defaults to active / most recently used.
- `--username`: Account name for authorized offline play. Currently disabled with offline mode.
- `--log-level`: Console level for the game's output: `off`, `error`, `warn`, `info` (default), `debug`, `trace`. Lines without a level (JVM warnings, stack traces) are always kept, and the untruncated log still lands in `logs/latest.log`, so filtering the console loses nothing.

The launch command refuses to start Java while authorization is unavailable. The runtime preparation command installs the exact Minecraft and selected compatible loader versions and downloads the corresponding libraries and assets.

---

## mcv update

Check or perform updates for mods and modpacks.

```bash
mcv update [--check] [--target <mc|loader|mod|modpack>]
mcv update --target modpack --from <archive> [--check]
```

Behavior:

- `--check`: Reports available newer versions without modifying files (a query, so it exits 0 even when updates exist; use `mcv lock --check` as the CI gate).
- `mcv update`: resolves updated mods and stages downloads before applying the candidate lock. Refuses incomplete or unrepairable selections; backs up an existing declared-mod lockfile before applying the validated plan.
- `mcv update --target mc`: Selects the latest Minecraft release through the `pin --lock` path and reports any mods that cannot follow.
- `mcv update --target loader`: Checks for a newer compatible Fabric, Forge, Quilt or NeoForge build; installs it before updating the declaration.
- `mcv update --target modpack`: Without an archive, checks Modrinth for a matching project name and reports available versions. This lookup does not install anything.
- `mcv update --target modpack --from <archive>`: Upgrade a client instance from the chosen local archive of the same declared pack and source. `--check` previews changes without modifying the instance. Conflicts with local files are reported rather than silently overwritten; see [modpack support](modpack-support.md).

---

## mcv login / mcv logout / mcv accounts

Manage local Minecraft account records and configuration.

```bash
mcv login
mcv logout <name|--all>
mcv accounts [--json]
```

Online login, token refresh, and offline launch are unavailable until mcv's own Microsoft application is approved to access the Minecraft service and the entitlement flow is verified. The program does not borrow another launcher's application ID.

Use `mcv config set microsoft-client-id <UUID>` or the `MCV_MICROSOFT_CLIENT_ID` environment variable for an authorized public application. The environment takes precedence; configuring a UUID alone does not grant access. Existing account records remain local and are not silently refreshed under another application. Older records require authorized reauthentication.

`mcv accounts` lists accounts without displaying tokens. `mcv logout` removes the chosen local record; it does not revoke tokens at Microsoft. Unreadable account data is not overwritten. Account files are saved atomically with owner-only permissions.

---

## mcv java

Java runtime management.

```bash
mcv java install <major_version>
mcv java list [--json]
```

- `install`: Downloads Adoptium OpenJDK to `~/.mcv/java/<major>/jdk` with SHA-256 verification.
- `list`: Lists managed JDK runtimes and auto-detected system Java installations.

---

## mcv list

Inspect cached versions and local instances. The combined JSON output includes the same `instances` array as `mcv list instances --json`.

```bash
mcv list [--json]
mcv list versions [--json]
mcv list instances [--json]
```

---

## mcv verify

Verify file integrity against `mcv.lock`.

```bash
mcv verify [--fix]
```

- Checks each recorded SHA-1, including local JARs. Legacy entries without a checksum are checked for existence.
- `--fix`: Re-downloads corrupted or missing files.
- Exits non-zero when anything fails verification, so it can gate CI. Local files that cannot be repaired always fail.

---

## mcv doctor

Diagnose environment health.

```bash
mcv doctor [--json]
```

Diagnostic checks:

- Malformed instance or lock files and unreadable or mismatched JARs appear in the issues list and set JSON `ok` to `false`.
- Java compatibility against version manifest.
- Account token validity and expiration.
- **Mod graph**: every jar in `mods/` is read (metadata, and the modules bundled inside it), then checked for missing required dependencies, version ranges the installed version fails (evaluated in the declaring loader's own dialect — fabric-loader predicates or Maven ranges), jars built for another loader, two top-level mods claiming one id, declared `breaks`/`conflicts` that are present, and a client-only jar in a server instance. Findings the metadata cannot decide are reported as "cannot verify", never as a violation.
- Global configuration and API key setup.

Not covered yet: Mixin overlaps, access-widener conflicts, resource overrides, bundled-library version clashes and a curated known-bad list (what ModLint does beyond this).

Facts are read from the bytes, so they are verified against the SHAs in `mcv.lock`, cached under `~/.mcv/jarfacts/` and only exist for jars that were actually downloaded.

---

## mcv backup

Back up world saves plus instance configuration (`mcv.toml`, `mcv.lock`, `options.txt`, `config/`) into a zip archive.

```bash
mcv backup [--output <path.zip | dir>]
```

- Instances without worlds yet are still backed up (configuration only) with a warning.
- `--output` accepts either a file path or a directory; the default is `~/mcv-backups/<name>-<YYYYMMDD>.zip`.

---

## mcv export

Export the current instance into a standard `.mrpack` (Modrinth format) archive for sharing and redistribution.

```bash
mcv export [--output <path>] [--include-saves]
```

Options:

- `--output` / `-o <path>`: Destination path (defaults to `<instance-name>.mrpack`).
- `--include-saves`: Pack `saves/` world files into the archive overrides.

Behavior:

- Both exporters require a matching declaration and lock. They reject destinations overlapping instance inputs and preserve existing archives when verification fails. Imported overrides retain their recorded side.
- Generates a standard `modrinth.index.json` referencing all installed online mods with exact SHA-1 / SHA-512 hashes and downloads URLs.
- Gathers configurations (`config/`), options (`options.txt`), and local mods into the `overrides/` folder.
- Automatically excludes sensitive tokens, logs, `.git/`, and temporary files.
- The exported archive contains the Modrinth index and overrides for import into compatible launchers. Entries originating from CurseForge cannot be exported as Modrinth downloads; the command refuses such entries instead of copying registry files or temporary authorized URLs.

---

## mcv cache

Global cache management.

```bash
mcv cache dir
mcv cache prune [--dry-run] [--older-than <days>]
```

- `dir`: Print cache root directory.
- `prune`: Removes installer workspaces and leftover temp files, plus any version or library that no registered instance references and that is older than `--older-than` days (default `7`). Asset objects are never pruned, and when no instance is registered the reference set is unknown, so versions and libraries are left untouched.
- Referenced loader profiles and their inherited libraries are retained. An unresolved selector prevents version and library pruning.
- `--dry-run` previews deletions without changing the registry or removing empty directories.

---

## mcv config

Manage global configuration (`~/.mcv/config.toml`).

```bash
mcv config get <key> [--json]
mcv config set <key> <value>
mcv config list [--json]
```

Supported keys:

| Key | Description | Default |
|---|---|---|
| `curseforge-key` | Authorized API key (masked on read; environment takes precedence) | empty |
| `curseforge-source` | `auto`, `official`, `mcim` | `auto` |
| `mirror` | Source for checksum-pinned, eligible redistributable artifacts: `auto`, `official`, `bmclapi`, `lightspeed` | `auto` |
| `microsoft-client-id` | Approved mcv-owned OAuth application UUID (environment takes precedence; online authentication remains unavailable pending approval) | empty |
| `proxy-url` | HTTP/HTTPS network proxy (unset = use environment or connect directly) | unset |
| `concurrency` | Concurrent downloads | 16 |
| `log-level` | Console level for `mcv run` / `mcvx run`: `off`, `error`, `warn`, `info`, `debug`, `trace` | info |

Proxy settings display only the endpoint or a placeholder. The legacy `proxy` setting is still readable for configuration compatibility, but it is not used to route around download permissions.

---

## mcvx install

Convert a Modrinth or CurseForge archive into a dedicated server instance.

```sh
mcvx install <pack> [-o <dir>] [-m <memory>] [--java-path <path>] [--accept-eula]
mcvx install --help
```

The output defaults to the archive stem and must be new or empty. The installer stages files, runtime, scripts, EULA and metadata together before publication. `--parallel`, `--proxy`, `--curseforge-source`, and `--minecraft-source` override shared configuration for this installation. Hash checks are enabled by default. Use `--keep-client` to retain client-side Modrinth entries, and `--filter-client` for optional CurseForge keyword-based matching. The selected files and exact versions are recorded in `mcv.lock`, and the installed loader's executable or argument files are recorded in the server launch description.

The installer writes `eula=false` unless the caller explicitly passes `--accept-eula`.

## mcvx init

Initialize a dedicated server in the current directory, optionally using an existing instance declaration.

```sh
mcvx init [--mc <version>] [--loader <none|fabric|forge|quilt|neoforge>] [--loader-version <version>] [--java-path <path>] [--memory <size>] [--agree-eula] [--port <25565>]
```

For Forge and Quilt, specify an exact loader version unless already recorded in the instance. An existing `server.properties` is retained. Vanilla initialization fetches the verified server artifact without installing the client.

## mcvx run

Launch the installed server. The EULA must be accepted. The checks cover `mcv.toml`, `mcv.lock`, `.mcvx-launch.toml`, the concrete Minecraft version, loader build, declared dependencies and required runtime files. A mod lock cannot replace or delete startup files.

```sh
mcvx run [--memory <size>] [--nogui[=false]] [--jvm-args <arg>]... [--log-level <LEVEL>]
```

Headless mode is the default. Use `--nogui=false` for the GUI and repeat `--jvm-args -Ddemo=a` for each JVM option. The generated startup scripts use the same launch target. Modern Forge and NeoForge use the platform-specific argument file, not a guessed `server.jar`. The recorded memory setting is used unless `--memory` overrides it.

## mcvx export / deploy

```sh
mcvx export [-o <path>]
mcvx deploy <target> [--remote-dir <path>] [--port <ssh-port>] [--identity <key>] [--run] [--agree-eula] [--memory <size>]
```

Both commands exclude client-only payloads. Missing or changed local server files and CurseForge entries without enough information to authorize a fresh download stop the export. Export creates a lightweight archive of the instance declaration, lock, `config/`, server settings and files with no download URL. Deploy transfers this archive using OpenSSH with SFTP-mode SCP (the client must support `scp -s`, and the server must support SFTP); the remote machine must already have `mcvx` available. This is a configuration bundle, not a full server backup. With `--run`, remote initialization and a detached server launch are attempted. A missing or failed remote runtime produces a nonzero exit. A running process does not guarantee that Minecraft has finished starting; check its server log. The default remote path is `~/mc-server` in the remote user's home. To authorize remote EULA acceptance, pass `--agree-eula` explicitly.
