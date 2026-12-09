fn main() {
    println!("cargo:rerun-if-env-changed=ZING_UPDATE_PUBKEY_B64");
    println!("cargo:rerun-if-env-changed=ZING_REQUIRE_SIGNED_UPDATES");

    let has_pubkey = std::env::var("ZING_UPDATE_PUBKEY_B64")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    let require_signed = std::env::var("ZING_REQUIRE_SIGNED_UPDATES")
        .map(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    if require_signed && !has_pubkey {
        panic!("ZING_REQUIRE_SIGNED_UPDATES is enabled, but ZING_UPDATE_PUBKEY_B64 is not set");
    }
    if !has_pubkey && std::env::var("PROFILE").as_deref() == Ok("release") {
        println!(
            "cargo:warning=ZING_UPDATE_PUBKEY_B64 is not set; auto-updater Ed25519 manifest signature verification is disabled"
        );
    }

    tauri_build::build()
}
