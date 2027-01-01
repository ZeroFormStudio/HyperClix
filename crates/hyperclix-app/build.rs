//! Embed the Windows application icon (resource ID 1, loaded by Explorer and GPUI) and PE metadata.
fn main() {
    println!("cargo:rerun-if-changed=assets/icons/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id("assets/icons/icon.ico", "1");
        res.set("ProductName", "HyperClix");
        res.set("FileDescription", "HyperClix");
        if let Err(err) = res.compile() {
            panic!("failed to compile Windows resource: {err}");
        }
    }
}
