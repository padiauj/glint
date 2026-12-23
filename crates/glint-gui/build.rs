//! Embeds the application icon into the Windows executable.

fn main() {
    println!("cargo:rerun-if-changed=glint-gui.rc");
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        // Without a resource compiler the build still succeeds; the exe just
        // has no icon of its own.
        let _ = embed_resource::compile("glint-gui.rc", embed_resource::NONE).manifest_optional();
    }
}
