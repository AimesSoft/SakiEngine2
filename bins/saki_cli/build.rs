fn main() {
    println!("cargo:rerun-if-env-changed=SAKI_BRAND_NAME");
    println!("cargo:rerun-if-env-changed=SAKI_BRAND_BUNDLE_ID");
}
