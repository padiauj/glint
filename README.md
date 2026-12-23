# Glint 🔍

**Extremely fast file name search across local NTFS (Windows) and APFS/HFS+ (macOS) volumes**

Glint is an open source Rust-based file search tool inspired by [Voidtools Everything](https://www.voidtools.com/)'s functionality, designed to provide near-instant file searches across millions of files.

## Features

- ⚡ **Lightning Fast Search**: Indexes millions of files in seconds using NTFS MFT (Master File Table)
- 🍎 **macOS**: Lists whole volumes from the filesystem catalog with `searchfs(2)` (no directory walk, no special permissions)
- 🔄 **Real-time Updates**: Monitors the USN Change Journal (Windows) or FSEvents (macOS) for instant index updates
- 🎯 **Flexible Queries**: Supports substring, wildcard, and regex patterns
- 🖥️ **Interactive TUI**: Beautiful terminal interface with real-time search
- 📦 **Portable Index**: Compressed index file for quick startup
- 🔌 **Extensible Architecture**: Clean abstraction for adding new filesystem backends

## Installation

### macOS App

Download `Glint-macos.zip` from the [latest release](https://github.com/padiauj/glint/releases/latest),
unzip it and move `Glint.app` to `/Applications`. Releases are signed with a Developer ID and
notarized by Apple.

The app updates itself: a few seconds after launch, and every 6 hours after that, it checks for a
newer release, installs it in the background and shows **Restart to update** in the status bar.
Quitting and reopening also picks up the new version. Only builds signed with Glint's Developer ID
are installed. Set `GLINT_NO_UPDATE=1` to turn this off.

The bundle includes the CLI. To keep it updated along with the app, link it onto your `PATH`:

```bash
ln -s /Applications/Glint.app/Contents/MacOS/glint /usr/local/bin/glint
```

### From Source

```bash
git clone https://github.com/glint-search/glint.git
cd glint
cargo build --release
```

The binary will be at `target/release/glint.exe` (`target/release/glint` on macOS).

### Requirements

- Windows 10/11 (NTFS backend), or
- macOS 10.15 or later (APFS and HFS+ backend). The background service is Windows-only for now;
  on macOS, `glint watch` keeps the index current.

## Usage

### Build the Index

First, build the file index. For best performance, run as Administrator:

```powershell
# Run as Administrator for MFT access (fastest)
glint index

# Or without admin (slower, uses directory traversal)
glint index
```

### Search Files

```bash
# Simple substring search
glint query readme

# Wildcard patterns
glint query "*.rs"
glint query "test?.txt"

# Regex patterns
glint query "r/test_\d+\.rs/"

# Filter by type
glint query --files-only "*.log"
glint query --dirs-only src

# Filter by extension
glint query -e rs -e toml config

# Limit results
glint query --limit 50 document
```

### Interactive Mode

Start the interactive TUI for real-time searching:

```bash
glint interactive
# or
glint i
```

**TUI Shortcuts:**
- `↑/↓` - Navigate results
- `PgUp/PgDn` - Page through results
- `Enter` - Open in Explorer
- `F2` - Copy path to clipboard
- `Ctrl+F` - Toggle files only
- `Ctrl+D` - Toggle directories only
- `Esc` - Exit

### Background Service (always-current index)

Like Everything, Glint can run a small Windows service that keeps the index in
memory, follows the NTFS change journal so it stays current, and answers
searches instantly for the CLI and the GUI:

```powershell
# As Administrator: installs to C:\Program Files\Glint, starts now and at boot
glint service install

glint service status      # is it installed / running / answering?
glint service stop
glint service start
glint service uninstall   # removes the service and its index
```

- The first start scans each NTFS volume; after that, restarts catch up by
  replaying the change journal from where the saved index left off.
- While it runs, `glint query`, `glint status`, `glint du`, the TUI and the GUI
  all use it automatically (the GUI shows "Live"). Pass `--local` to use a
  private per-user index instead.
- The index lives in `C:\ProgramData\glint` (plus `service.log`). An optional
  `glint.toml` there selects volumes, same format as the user config.
- Any locally logged-on user can query file *names* through the service
  (remote connections are refused), as with Everything.

Without the service, `glint watch` does the same job in the foreground for the
per-user index (run it as Administrator).

### Disk Usage

See what is taking up space, largest first. File sizes are read straight from
the NTFS Master File Table while indexing (no directory walk), so this needs an
index built as Administrator.

```bash
# Largest folders/files at the root of every indexed volume
glint du

# Drill into a folder
glint du C:\Users --top 10

# Logical file sizes instead of space allocated on disk
glint du --logical
```

The GUI has the same data as a WizTree-style treemap under **Disk Usage**
(or start it there with `glint-gui --disk-usage [PATH]`). Double-click to zoom
into a folder, Backspace to go up, right-click for Open / Show in Explorer.

### Other Commands

```bash
# Show index status
glint status

# Clear the index
glint clear
```

## Query Syntax

| Pattern | Description | Example |
|---------|-------------|---------|
| `text` | Substring match | `readme` matches "README.md" |
| `*` | Match any characters | `*.rs` matches "main.rs" |
| `?` | Match single character | `test?.txt` matches "test1.txt" |
| `r/pattern/` | Regex pattern | `r/test_\d+/` matches "test_123" |
| `ext:rs` | Filter by extension | `config ext:toml` |
| `ext:rs,txt` | Multiple extensions | `doc ext:md,txt` |
| `file:` | Files only | `file: *.log` |
| `dir:` | Directories only | `dir: src` |
| `path:` | Search in full path | `path: users` |
| `in:C:\Users` | Path prefix filter | `in:C:\Projects *.rs` |

## Configuration

Configuration is stored in `%APPDATA%\glint\glint.toml`:

```toml
[general]
auto_start_usn = true
max_results = 10000
log_level = "info"

[exclude]
paths = ["C:\\Windows\\Temp", "C:\\$Recycle.Bin"]
patterns = ["*.tmp", "~$*", "Thumbs.db"]

[performance]
compress_index = true
parallel_search = true

[volumes]
# Empty = index all NTFS volumes
include = []
exclude = ["D:"]
```

## Architecture

Glint is designed with extensibility in mind:

```
crates/
├── glint-core/           # Platform-agnostic core
│   ├── backend.rs        # FileSystemBackend trait
│   ├── index.rs          # In-memory index
│   ├── search.rs         # Query parsing and matching
│   ├── persistence.rs    # Index serialization
│   └── config.rs         # Configuration management
│
├── glint-backend-ntfs/   # Windows NTFS backend
│   ├── mft.rs            # MFT enumeration
│   ├── usn.rs            # USN journal monitoring
│   └── volume.rs         # Volume discovery
│
├── glint-backend-macos/  # macOS APFS/HFS+ backend
│   ├── attrs.rs          # searchfs catalog scan, lookups by file id
│   ├── scan.rs           # Paths from parent links
│   ├── volumes.rs        # Volume discovery, firmlinks (/Users -> data volume)
│   └── watch.rs          # FSEvents monitoring
│
└── glint-cli/            # CLI and TUI
    ├── commands/         # CLI commands
    └── tui/              # Terminal UI
```

### Adding a New Backend

To add support for a new filesystem (e.g., ext4 on Linux):

1. Create a new crate: `glint-backend-ext4`
2. Implement the `FileSystemBackend` trait
3. Register it in the CLI

```rust
use glint_core::backend::{FileSystemBackend, VolumeInfo, FileRecord};

pub struct Ext4Backend;

impl FileSystemBackend for Ext4Backend {
    fn list_volumes(&self) -> anyhow::Result<Vec<VolumeInfo>> {
        // Enumerate ext4 volumes
    }

    fn full_scan(&self, volume: &VolumeInfo, ...) -> anyhow::Result<Vec<FileRecord>> {
        // Scan using /proc/mounts or similar
    }

    fn watch_changes(&self, volume: VolumeInfo, ...) -> anyhow::Result<WatchHandle> {
        // Use inotify or fanotify
    }
    
    // ...
}
```

## Permissions

For best performance, run Glint as Administrator or grant "Perform Volume Maintenance Tasks" privilege. This enables:

- Direct MFT reading (10x faster indexing)
- USN Change Journal access (real-time updates)

Without elevation, Glint falls back to slower but functional methods.

On macOS no special permissions are needed: the catalog scan lists every entry, including
folders that privacy protection hides from a directory walk.

## Contributing

Contributions are welcome! Please:

1. Fork the repository
2. Create a feature branch
3. Make your changes
4. Run tests: `cargo test --all`
5. Submit a pull request

### Releasing

Releases are signed and notarized in CI with secrets in the GitHub environment `release`. Set them
up once, from your own terminal (keys go straight from files into `gh secret set`):

```bash
scripts/release-secrets.sh environment
scripts/release-secrets.sh certificate-request   # then create the Developer ID certificate it describes
scripts/release-secrets.sh certificate ~/Downloads/developerID_application.cer
scripts/release-secrets.sh notary ~/.appstoreconnect/private_keys/AuthKey_<ID>.p8 <issuer ID>
```

To release, set the new version in the workspace `Cargo.toml`, run `cargo check` to update `Cargo.lock`,
commit, then tag and push:

```bash
git tag v0.2.0
git push origin main v0.2.0
```

The `Release` workflow checks that the tag matches the version, builds a universal `Glint.app`
with `scripts/bundle-macos.sh`, signs and notarizes it, and publishes it as `Glint-macos.zip`. Installed apps pick it up
within 6 hours, or on their next launch. Run the script locally to build the same bundle into
`dist/`.

## License

- MIT license 


## Acknowledgments
- Inspired by [Voidtools Everything](https://www.voidtools.com/)