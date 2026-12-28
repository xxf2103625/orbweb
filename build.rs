//! The UI feature embeds a built frontend. API-only builds use --no-default-features.

use std::path::Path;

fn main() {
    println!("cargo::rerun-if-changed=web/dist");
    if std::env::var_os("CARGO_FEATURE_UI").is_none() {
        return;
    }

    let index = Path::new("web/dist/index.html");
    let assets = Path::new("web/dist/assets");
    let nonempty = |path: &Path| path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0);
    let has_script = std::fs::read_dir(assets).is_ok_and(|entries| {
        entries.filter_map(Result::ok).any(|entry| {
            let path = entry.path();
            path.extension().is_some_and(|ext| ext == "js") && nonempty(&path)
        })
    });
    assert!(
        nonempty(index) && has_script,
        "UI feature requires a nonempty web/dist/index.html and JavaScript asset; run `cd web && pnpm install --frozen-lockfile && pnpm build`, or build the API only with `cargo build --no-default-features`"
    );
}
