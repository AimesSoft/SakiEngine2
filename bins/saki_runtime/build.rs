include!("../../crates/saki_assets/build_fingerprint_calc.rs");

fn main() {
    println!("cargo:rerun-if-env-changed=SAKI_BRAND_NAME");
    println!("cargo:rerun-if-env-changed=SAKI_BRAND_BUNDLE_ID");
    emit_saki_engine_build_fingerprint();
}
