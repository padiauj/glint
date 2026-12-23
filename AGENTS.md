# Agent instructions

## Build and install after every change

When you change code, build it and install it before you report the work as done. The user runs the installed
copies, not `target/`.

- GUI (`crates/glint-gui`): build a release, copy it and the icon into the app bundle and re-sign it.

  ```sh
  cargo build --release -p glint-gui
  cp target/release/glint-gui /Applications/Glint.app/Contents/MacOS/glint-gui
  cp assets/Glint.icns /Applications/Glint.app/Contents/Resources/Glint.icns
  codesign --force --sign - /Applications/Glint.app
  codesign -v /Applications/Glint.app
  ```

- CLI (`crates/glint-cli`, installed as `~/.cargo/bin/glint`):

  ```sh
  cargo install --path crates/glint-cli
  ```

- A change to `crates/glint-core` reaches both, so install both.

If the app or a `glint` process is running, tell the user it needs a restart to pick up the new build. In your
report, say what you installed and when.
