//! The converter's window wants version 6 of the common controls (themed buttons, edit
//! fields and progress bars); without a manifest asking for it Windows hands out the old
//! version 5 look. MSVC's linker writes and embeds that manifest itself, so no resource
//! compiler is needed. Other linkers get the old look, which works the same.
fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' \
             version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
}
