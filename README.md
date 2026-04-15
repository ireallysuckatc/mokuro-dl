# mokuro-dl

A fast CLI tool to download CBZ volumes from mokuro.moe.

`mokuro-dl` fetches the Mokuro catalog, resolves the series you requested with ranked search, then downloads selected volumes with concurrent workers.

## Features

- Ranked series search using both series name and folder path
- Interactive fallback selection when matches are ambiguous
- Volume range selection (`1-5`, `72`, `70-`, `-5`, `1,3,5`)
- Concurrent downloads with configurable job count
- Optional `aria2c` acceleration (with automatic fallback to built-in HTTP)
- Automatic retries with exponential backoff on failed downloads
- Resume support for the built-in downloader using partial `.part` files
- Safe file and directory naming
- Dry-run mode and list-only mode

## Requirements

- Rust toolchain (stable)
- Optional: `aria2c` in PATH for faster downloads

## Build

```bash
cargo build --release
```

Binary output:

```text
target/release/mokuro-dl
```

## Run

```bash
cargo run -- "Series Name"
```

Or run the release binary directly:

```bash
./target/release/mokuro-dl "Series Name"
```

## Usage

```text
mokuro-dl [OPTIONS] <MANGA>
```

Arguments:

- `MANGA`: Series title or folder path from Mokuro catalog

Options:

- `-o, --output <DIR>`: Base output directory (default: current directory)
- `-v, --volumes <RANGE>`: Volume selection expression
- `-j, --jobs <N>`: Max concurrent downloads (default: 4)
- `--list`: Show matched volumes only, do not download
- `--no-aria2c`: Force built-in HTTP downloader
- `--keep-names`: Keep original Mokuro volume filenames
- `--dry-run`: Show planned downloads without writing files
- `-h, --help`: Show help
- `-V, --version`: Show version

## Volume Range Syntax

All ranges are 1-indexed.

- `1-5` -> volumes 1 through 5
- `72` -> only volume 72
- `70-` -> volume 70 through last volume
- `-5` -> volume 1 through 5
- `1,3,5` -> only volumes 1, 3, and 5

## Examples

List all volumes for a series:

```bash
./target/release/mokuro-dl "One Piece" --list
```

Download specific volumes:

```bash
./target/release/mokuro-dl "One Piece" -v "1-3,10" -j 6
```

Download into a custom folder:

```bash
./target/release/mokuro-dl "One Piece" -o ./downloads
```

Use built-in downloader only:

```bash
./target/release/mokuro-dl "One Piece" --no-aria2c
```

Preview actions without downloading:

```bash
./target/release/mokuro-dl "One Piece" --dry-run
```

## Search Behavior

- Exact and near-exact queries are auto-resolved.
- If multiple close matches exist, an interactive picker is shown.
- Picker entries include:
  - series name
  - catalog path
  - volume count

## Output Layout

Downloads are placed in:

```text
<output>/<sanitized_series_name>/*.cbz
```

By default, files are renamed to `Volume X.cbz` when the tool can extract volume numbers.
Use `--keep-names` to preserve original names.

## Notes

- If `aria2c` is unavailable, the tool automatically falls back to the built-in downloader.
- Failed downloads are retried automatically with exponential backoff.
- Built-in downloader resumes from existing `.part` files when possible.

## License

MIT. See `LICENSE`.