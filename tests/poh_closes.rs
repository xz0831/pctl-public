#[path = "../build_support/poh_closes.rs"]
mod poh_closes;

#[test]
fn poh_closes_only_on_explicit_request() {
    poh_closes::check(std::path::Path::new(env!("CARGO_MANIFEST_DIR")));
}
