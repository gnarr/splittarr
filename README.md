# Splittarr

Splittarr is a small companion service for [Lidarr](https://lidarr.audio/) that handles albums delivered as a single audio file plus one or more CUE sheets.

Lidarr usually expects individual track files. When a single-file album fails to import, Splittarr detects that failed queue item, finds the CUE file, splits the referenced audio into FLAC tracks, records the full processing history in SQLite, and removes only those generated files after Lidarr has imported them.

## What it does

Splittarr continuously polls Lidarr's download queue and looks for queue records where:

- the download status is `completed`
- the tracked download state is `importFailed`
- the record has a download ID
- the record has an output path

For each matching download, Splittarr:

1. scans the download output directory recursively for `.cue` files
2. parses each CUE file
3. checks that the CUE file references an audio file in the same directory
4. cuts the referenced audio into FLAC tracks in that directory
5. stores input snapshots, cue-sheet results, generated track paths, file sizes, and errors in a SQLite database
6. serves a small built-in web UI showing tracked downloads, statuses, and detail pages
7. waits for the download to disappear from Lidarr's queue
8. deletes the generated tracks it previously recorded
9. keeps the download row in the database and marks it `completed`

Splittarr does **not** delete the original album file, the CUE file, or arbitrary files in the download directory. Cleanup is based on the exact generated track paths recorded during splitting.

## Why this exists

A common problematic album layout looks like this:

```text
Album/
├── album.cue
└── album.flac
````

Lidarr may fail to import this because it wants separate track files. Splittarr turns it into something like:

```text
Album/
├── album.cue
├── album.flac
├── Artist - Album - 01 - First Track.flac
├── Artist - Album - 02 - Second Track.flac
└── Artist - Album - 03 - Third Track.flac
```

Lidarr can then import the generated tracks. Once Lidarr no longer reports the download in its queue, Splittarr deletes the generated split files so the download directory is cleaned up while keeping the full history in its database and UI.

Splittarr serves a built-in monitoring UI. By default it listens on `127.0.0.1:9899`.
The UI does not implement authentication, so avoid binding it to a public interface.
The UI includes:

- a download history page at `/`
- a detail page per tracked download at `/downloads/{download_id}`
- lifecycle state, Lidarr state, cue results, input and output file snapshots, file sizes, and cleanup status

## Requirements

Splittarr decodes and encodes audio itself; no external audio tools are needed on the host or in the Docker image.

It reads FLAC and plain PCM WAV (format tag 1) and writes FLAC tracks at the source's sample rate, bit depth and channel count. Other inputs, including `WAVE_FORMAT_EXTENSIBLE` and floating-point WAV, fail with "unsupported audio format".

## Docker Compose

```yaml
services:
  splittarr:
    image: gnarr/splittarr:latest
    container_name: splittarr
    restart: unless-stopped

    environment:
      SPLITTARR_LIDARR__URL: http://lidarr:8686
      SPLITTARR_LIDARR__API_KEY: ${LIDARR_API_KEY}

      # Optional, defaults shown:
      SPLITTARR_DATA_DIR: /config
      SPLITTARR_CHECK_FREQUENCY_SECONDS: 60
      SPLITTARR_SERVER__BIND_ADDRESS: 127.0.0.1:9899
      SPLITTARR_LOGGING__DOWNLOAD_LOG_ENABLED: "true"
      SPLITTARR_LIDARR__MANUAL_IMPORT_ENABLED: "false"
      SPLITTARR_GNUDB__DISC_LOOKUP_ENABLED: "false"
      SPLITTARR_GNUDB__SERVER: gnudb.gnudb.org
      SPLITTARR_GNUDB__USER_EMAIL: ""
      SPLITTARR_CUE__STRICT: "false"
      SPLITTARR_CUE__LEGACY_ENCODINGS: "windows-1251,windows-1250"
      SPLITTARR_SPLITTER__OVERWRITE: "true"
      SPLITTARR_SPLITTER__FORMAT: "%p - %a - %n - %t"
      SPLITTARR_SPLITTER__PREGAP: discard

    volumes:
      - ./config:/config
      - /path/to/media:/data
```

The important bit is that Splittarr must see the same download paths that Lidarr reports in its queue.

For example, if Lidarr reports a failed download path as:

```text
/data/downloads/Artist/Album
```

then Splittarr must also be able to access that exact path inside its container.

## Configuration

Splittarr can be configured with a TOML file, environment variables, or both.

Configuration is loaded in this order, with later sources overriding earlier ones:

1. built-in defaults
2. `config.toml` in the current directory
3. `/config/config.toml`
4. the platform config directory, for example `~/.config/splittarr/config.toml`
5. the file passed with `-c` or `--config`
6. environment variables prefixed with `SPLITTARR_`

### Example config file

```toml
data_dir = "/config"
check_frequency_seconds = 60

[server]
bind_address = "127.0.0.1:9899"

[logging]
download_log_enabled = true

[gnudb]
disc_lookup_enabled = false
# Use "gnudb.gnudb.org", your signup host like "7vrcg0sd.gnudb.org",
# or just the unique signup code like "7vrcg0sd".
server = "gnudb.gnudb.org"
user_email = ""

[musicbrainz]
disc_lookup_enabled = true
base_url = "https://musicbrainz.org"
trust_disc_lookup = false
add_missing_release_group_enabled = false

[lidarr]
url = "http://lidarr:8686"
api_key = "your-lidarr-api-key"
manual_import_enabled = true

[cue]
strict = false
legacy_encodings = ["windows-1251", "windows-1250"]

[splitter]
overwrite = true
format = "%p - %a - %n - %t"
pregap = "discard"
```

Run with an explicit config file:

```bash
splittarr --config /path/to/config.toml
```

or:

```bash
splittarr -c /path/to/config.toml
```

### Environment variables

Nested configuration keys use a double underscore.

```bash
export SPLITTARR_LIDARR__URL=http://lidarr:8686
export SPLITTARR_LIDARR__API_KEY=your-lidarr-api-key
export SPLITTARR_LIDARR__MANUAL_IMPORT_ENABLED=true
export SPLITTARR_LOGGING__DOWNLOAD_LOG_ENABLED=true
export SPLITTARR_GNUDB__DISC_LOOKUP_ENABLED=false
export SPLITTARR_GNUDB__SERVER=gnudb.gnudb.org
export SPLITTARR_GNUDB__USER_EMAIL=user@example.com
export SPLITTARR_MUSICBRAINZ__DISC_LOOKUP_ENABLED=true
export SPLITTARR_MUSICBRAINZ__BASE_URL=https://musicbrainz.org
export SPLITTARR_MUSICBRAINZ__TRUST_DISC_LOOKUP=false
export SPLITTARR_MUSICBRAINZ__ADD_MISSING_RELEASE_GROUP_ENABLED=false
export SPLITTARR_CUE__LEGACY_ENCODINGS=windows-1251,windows-1250
export SPLITTARR_CHECK_FREQUENCY_SECONDS=60
export SPLITTARR_SERVER__BIND_ADDRESS=127.0.0.1:9899
export SPLITTARR_SPLITTER__FORMAT="%p - %a - %n - %t"
export SPLITTARR_SPLITTER__PREGAP=discard

splittarr
```

## Configuration reference

| Setting                   | Environment variable                | Default                                | Description                                                |
| ------------------------- | ----------------------------------- | -------------------------------------- | ---------------------------------------------------------- |
| `data_dir`                | `SPLITTARR_DATA_DIR`                | platform data dir, `/config` in Docker | Directory used for Splittarr's SQLite database.            |
| `check_frequency_seconds` | `SPLITTARR_CHECK_FREQUENCY_SECONDS` | `60`                                   | How often Splittarr polls Lidarr's queue.                  |
| `server.bind_address`     | `SPLITTARR_SERVER__BIND_ADDRESS`    | `127.0.0.1:9899`                       | Address for the built-in web UI and health endpoint.       |
| `logging.download_log_enabled` | `SPLITTARR_LOGGING__DOWNLOAD_LOG_ENABLED` | `true` | Whether Splittarr writes `splittarr.log` into processed download folders. |
| `gnudb.disc_lookup_enabled` | `SPLITTARR_GNUDB__DISC_LOOKUP_ENABLED` | `false` | Whether Splittarr may use CUE `REM DISCID` values to ask GnuDB for release-selection hints. |
| `gnudb.server`            | `SPLITTARR_GNUDB__SERVER`           | `gnudb.gnudb.org`                       | GnuDB hostname or signup code, for example `7vrcg0sd.gnudb.org` or `7vrcg0sd`. |
| `gnudb.user_email`        | `SPLITTARR_GNUDB__USER_EMAIL`       | empty                                  | Email used in GnuDB's required `hello` field; required when GnuDB lookup is enabled. |
| `musicbrainz.disc_lookup_enabled` | `SPLITTARR_MUSICBRAINZ__DISC_LOOKUP_ENABLED` | `true` | Whether Splittarr may calculate a MusicBrainz Disc ID from CUE/audio lengths and query MusicBrainz before GnuDB fallback. |
| `musicbrainz.base_url` | `SPLITTARR_MUSICBRAINZ__BASE_URL` | `https://musicbrainz.org` | MusicBrainz base URL. |
| `musicbrainz.trust_disc_lookup` | `SPLITTARR_MUSICBRAINZ__TRUST_DISC_LOOKUP` | `false` | Whether a successful MusicBrainz Disc ID match may override the initial CUE-title album match and choose another compatible Lidarr album/release for the same artist. |
| `musicbrainz.add_missing_release_group_enabled` | `SPLITTARR_MUSICBRAINZ__ADD_MISSING_RELEASE_GROUP_ENABLED` | `false` | Whether Splittarr may add a missing Lidarr album for the same artist from a single MusicBrainz release-group Disc ID result before manual-import fallback gives up. |
| `lidarr.url`              | `SPLITTARR_LIDARR__URL`             | required                               | Base URL for Lidarr, for example `http://lidarr:8686`.     |
| `lidarr.api_key`          | `SPLITTARR_LIDARR__API_KEY`         | required                               | Lidarr API key.                                            |
| `lidarr.manual_import_enabled` | `SPLITTARR_LIDARR__MANUAL_IMPORT_ENABLED` | `true` | Whether Splittarr should ask Lidarr to manually import generated tracks after splitting. |
| `cue.strict`              | `SPLITTARR_CUE__STRICT`             | `false`                                | Whether CUE parsing should run in strict mode.             |
| `cue.legacy_encodings`    | `SPLITTARR_CUE__LEGACY_ENCODINGS`   | `windows-1251, windows-1250`           | Comma-separated legacy encoding labels to try after UTF-8 fails. TOML uses an array of strings. |
| `splitter.overwrite`      | `SPLITTARR_SPLITTER__OVERWRITE`     | `true`                                 | Whether a split overwrites track files that already exist. When `false`, a split whose tracks already exist is skipped. |
| `splitter.format`         | `SPLITTARR_SPLITTER__FORMAT`        | `%p - %a - %n - %t`                    | Track file name format; see [Output filename format](#output-filename-format). |
| `splitter.pregap`         | `SPLITTARR_SPLITTER__PREGAP`        | `discard`                              | `discard` or `keep`: what happens to audio before the first track's `INDEX 01`; see [Pregap](#pregap). |

The `[splitter]` section replaces `[shnsplit]`. Splittarr refuses to start while a `[shnsplit]` section or a `SPLITTARR_SHNSPLIT__*` variable is set: rename `overwrite` and `format` to `[splitter]` / `SPLITTARR_SPLITTER__*`, and remove `path`.

Splittarr always tries UTF-8 before `cue.legacy_encodings`. Legacy values may use labels recognized by `encoding_rs`, such as `windows-1252` or `shift_jis`; invalid labels stop Splittarr during startup. Legacy encodings are tried in the configured order, and the first one whose decoded CUE parses and whose `FILE` references all exist relative to the CUE directory is used. Non-ASCII file names usually match under only one encoding; when the file names are plain ASCII (for example `CDImage.flac`), every encoding matches and the first one wins, so list the encoding most of your library uses first. Set the TOML value to `[]`, or the environment variable to an empty string, to disable legacy fallbacks.

MusicBrainz lookup is enabled by default. Splittarr reads referenced WAV/FLAC lengths, calculates a true MusicBrainz Disc ID, asks MusicBrainz `/ws/2/discid`, and selects a Lidarr release when MusicBrainz and Lidarr agree on a compatible release. If MusicBrainz is disabled or inconclusive, Splittarr falls back to GnuDB.

`musicbrainz.trust_disc_lookup` is a stronger, separate opt-in. Leave it `false` if Splittarr should only use MusicBrainz as a release-ID tie breaker inside the album Lidarr already matched from the CUE/download title. Set it to `true` if you want a MusicBrainz Disc ID match to be trusted enough to search the same Lidarr artist for another album whose title matches the MusicBrainz release or release-group title. Even when enabled, Splittarr still requires compatible track counts and still runs the final generated-track-to-Lidarr-track mapping before starting manual import.

`musicbrainz.add_missing_release_group_enabled` is disabled by default because it can change your Lidarr library. When enabled, if MusicBrainz Disc ID lookup returns releases that all belong to one release group and Splittarr cannot find a compatible Lidarr release, Splittarr asks Lidarr for `lidarr:<release-group-mbid>`, adds that album for the same artist as unmonitored, does not trigger a Lidarr search/download, and then tries the manual import again against the newly added album.

GnuDB lookup only uses 8-character CDDB/freeDB-style `REM DISCID` values from CUE files. If GnuDB registration says to change `gnudb.gnudb.org` to `<code>.gnudb.org`, put either that hostname or just `<code>` in `gnudb.server`; Splittarr builds the required plain HTTP CDDB endpoint internally.

## Output filename format

Splittarr builds each track's file name from `splitter.format`, which is checked at startup. An unknown placeholder stops Splittarr.

The default is:

```text
%p - %a - %n - %t
```

The placeholders are:

| Placeholder | Meaning      |
| ----------- | ------------ |
| `%p`        | performer    |
| `%a`        | album        |
| `%n`        | track number |
| `%t`        | track title  |
| `%%`        | a literal `%` |

So the default format creates filenames like:

```text
Artist - Album - 01 - Track Title.flac
```

A `/` in the name becomes `-`; `< > : " \ | ? *` and control characters become `_`. A split whose tracks would get the same file name fails.

## Pregap

Every track starts at its `INDEX 01`, so audio before a `FILE`'s first `INDEX 01` is never part of a track.

In the CUE's first `FILE` with audio tracks that audio is the pregap, such as a hidden track, unless a data track comes first in that `FILE`. It is discarded by default. With `splitter.pregap = "keep"` it is written as track `00`, titled `pregap` (`Artist - Album - 00 - pregap.flac` with the default format), and offered to Lidarr. If the full set cannot be matched, Splittarr retries manual import without track 00. Normal cleanup still applies to track 00. In every later `FILE` it is discarded under either setting.

## Overwrite behavior

By default, Splittarr overwrites track files that already exist.

That means generated files with the same names may be overwritten. This is usually what you want for repeated processing of the same failed download, but it is worth being aware of. With overwriting disabled, Splittarr skips the split if it finds existing tracks before cutting. The download's *Last Error* in the web UI names those tracks. If a destination appears during cutting, publication stops at that track and leaves the existing file untouched. Tracks already published remain in place. Splittarr retries the incomplete split while the download is queued, reusing published tracks only if their identity and size still match and the source audio, CUE contents, and split settings are unchanged. When the plan changes, Splittarr drops obsolete track records and leaves files outside the new plan untouched. If an earlier split lacks this information or the plan has changed, existing destinations still block a retry with overwriting disabled. Move them aside or enable overwriting to proceed.

While an album is being cut, its tracks are hidden files named `.splittarr-<n>.partial`; they get their final names once all of them are written. If a split fails before publishing any tracks, Splittarr retries it on the next processing cycle. Before retrying, it removes that CUE’s recorded partials and clears their database entries, including entries for missing files. Cleanup checks file identity and size. If a partial has changed or was recorded by an older version without identity information, the retry waits until you move the file aside. Partial files are never offered to Lidarr. Each split uses unused names so it cannot replace source audio or other files. After an interruption, unrecorded partial files may need manual cleanup.

If Splittarr is stopped in the short moment between naming the tracks and recording them, the next run finds tracks that already exist. With overwriting disabled, Splittarr reports the conflicting tracks in *Last Error* and retries while the download remains in the queue. Move the conflicting files aside, or enable overwriting and restart Splittarr to replace them on the next cycle.

To disable overwriting:

```toml
[splitter]
overwrite = false
```

or:

```bash
SPLITTARR_SPLITTER__OVERWRITE=false
```

## How cleanup works

Splittarr keeps a SQLite database in `data_dir/data.db`.

It stores:

* Lidarr download IDs
* lifecycle state and timestamps
* discovered CUE files
* input file snapshots and sizes
* split status per CUE file
* generated track paths and sizes
* cleanup status per generated track
* the last processing error, if any

When a tracked download disappears from Lidarr's queue, Splittarr assumes Lidarr has either imported it or no longer needs it. Splittarr then deletes only the generated tracks recorded in its database.

If a generated track is already gone, Splittarr records that as `missing` and continues cleanup. Tracked downloads are never deleted from the database.

## Running locally

Build:

```bash
cargo build --release
```

Run with a config file:

```bash
cargo run -- --config config.toml
```

Run tests:

```bash
cargo test
```

The integration tests in `tests/` split real audio, so they need the same tools as a host install (see [Requirements](#requirements)).

Two kinds of test are marked `#[ignore]`:

- Tests in a `pending` module state behaviour the splitter does not have yet, and fail until it does.
- `tests/split_real_music.rs` splits a freely licensed disc rip by the CUE sheet its ripper wrote. It downloads about 773 MB into `target/tmp/downloads`, Cargo's directory for integration-test data. The test names its rip with its licence and source. A file is checked against its SHA-1 when it is downloaded and reused on later runs until `cargo clean`. To run it:

```bash
cargo test --release --test split_real_music -- --ignored
```

## Troubleshooting

### Splittarr finds no CUE files

Check that the path reported by Lidarr exists from Splittarr's point of view.

This is especially common with Docker. Lidarr and Splittarr need compatible volume mappings. If Lidarr reports `/data/downloads/foo`, Splittarr must also be able to read `/data/downloads/foo`.

### Lidarr API requests fail

Check:

* `SPLITTARR_LIDARR__URL`
* `SPLITTARR_LIDARR__API_KEY`
* container networking
* whether Lidarr is reachable from the Splittarr container

For Docker Compose, using the service name usually works:

```yaml
SPLITTARR_LIDARR__URL: http://lidarr:8686
```

### Splitting fails

Check that:

* the audio is FLAC or plain PCM WAV
* the CUE file references an audio file in the same directory
* the referenced audio filename matches exactly
* Splittarr has write permission in the download directory

### Files are split but Lidarr still does not import them

Splittarr only creates track files. Lidarr still needs to be able to see and import those files itself.

Check that Lidarr and Splittarr share the same media/download volume paths.

### Generated files are not cleaned up

Cleanup happens after the download disappears from Lidarr's queue.

If the item remains in Lidarr's queue, Splittarr keeps the generated files in place so Lidarr can still import them.

## Notes and limitations

* Splittarr is designed for single-file albums with CUE sheets.
* CUE files are searched recursively inside the failed download output path.
* A CUE file is skipped if it names no audio track, or if none of the audio files it references exist in its own directory.
* Generated files are FLAC files.
* Splittarr runs continuously; it is not a one-shot CLI tool.
* Splittarr only processes Lidarr queue items with `status = completed` and `trackedDownloadState = importFailed`.

## License

Licensed under either of:

- Apache License, Version 2.0
- MIT License

at your option.
