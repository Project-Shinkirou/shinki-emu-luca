fn main() {
    // CoreKit packages this cdylib as a framework in the signed host.
    // Leave executable and host-side build tool link commands untouched.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("ios") {
        let id = "shinki.emu.luca";
        println!("cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/{id}.framework/{id}");
    }
}
