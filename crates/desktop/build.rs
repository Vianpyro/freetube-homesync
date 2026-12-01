//! Embeds the Windows manifest (themed controls, per-monitor DPI, UTF-8 code page).
fn main() {
    println!("cargo:rerun-if-changed=freetube-homesync.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("freetube-homesync.rc", embed_resource::NONE)
            .manifest_required()
            .unwrap();
    }
}
