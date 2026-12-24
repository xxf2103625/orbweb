//! The management page: `web/dist`, compiled into the binary, served under `/ui/`.
//!
//! The page itself is a React app built by pnpm + vite (see `web/`); what lives here is only the
//! part that has to be Rust: putting the built files in the binary, and answering for them.
//! A tree that never ran `pnpm build` still compiles — `build.rs` creates an empty `web/dist` for
//! exactly that case — and then `/ui/` says what is missing instead of serving an empty directory
//! as if it were a page.

/// Whether this build carries the page at all. `server.admin.ui` is the runtime switch; this is the
/// compile-time one, and the two disagreeing is worth a line at start-up.
pub const EMBEDDED: bool = cfg!(feature = "ui");

pub struct Asset {
    pub bytes: &'static [u8],
    pub content_type: String,
    /// Hashed file names (`assets/index-BnKqGDy5.js`) can never go stale, so the browser may keep
    /// them for a year; `index.html` names them, so it must not be cached at all.
    pub immutable: bool,
}

/// One path under `/ui/`, resolved the way a single-page app has to be: an unknown path with no
/// extension is one of the app's own routes (`/ui/sites`, `/ui/site/app`), so it gets `index.html`
/// and the router decides. A path that looks like a file but is missing stays a 404, because
/// falling back there would hand an HTML page to whoever asked for a stylesheet.
#[cfg(feature = "ui")]
pub fn lookup(path: &str) -> Option<Asset> {
    use include_dir::{Dir, include_dir};

    static DIST: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web/dist");

    let path = path.trim_matches('/');
    if path.split('/').any(|part| part == "..") {
        return None;
    }
    let requested = if path.is_empty() { "index.html" } else { path };
    let found = DIST.get_file(requested).or_else(|| {
        if requested.contains('.') {
            None
        } else {
            DIST.get_file("index.html")
        }
    })?;
    // The type comes from the file actually served, not from what was asked for: an app route
    // (`/ui/sites`) is answered with `index.html`, and calling that octet-stream would have the
    // browser download the page instead of rendering it.
    let guessed = mime_guess::from_path(found.path())
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_string();
    Some(Asset {
        bytes: found.contents(),
        content_type: with_charset(&guessed),
        immutable: path.starts_with("assets/"),
    })
}

#[cfg(not(feature = "ui"))]
pub fn lookup(_path: &str) -> Option<Asset> {
    None
}

/// `text/html` and the scripts need `; charset=utf-8`, or a browser guesses latin-1 and the Chinese
/// labels arrive mojibake'd. Only the embedded tree needs it: without the `ui` feature there is no
/// asset to name a type for.
#[cfg(feature = "ui")]
fn with_charset(content_type: &str) -> String {
    if content_type.starts_with("text/")
        || content_type.ends_with("/javascript")
        || content_type.ends_with("/json")
    {
        format!("{content_type}; charset=utf-8")
    } else {
        content_type.to_string()
    }
}

/// What `/ui/` answers when there is nothing to serve, phrased so the reader can tell which of the
/// two reasons it is: no page in this binary, or `ui: false` in the configuration.
pub const MISSING: &str = "no management page in this binary: it was built without the embedded \
                           assets (--no-default-features, or `web/dist` was empty at build time)";

#[cfg(all(test, feature = "ui"))]
mod tests {
    use super::*;

    /// A checkout that never ran `pnpm build` embeds an empty directory, so there is nothing to
    /// resolve; the assertions below are about the built tree.
    fn built() -> bool {
        lookup("index.html").is_some()
    }

    #[test]
    fn an_app_route_falls_back_to_the_page_and_a_missing_asset_does_not() {
        if !built() {
            return;
        }
        let page = lookup("/ui/sites").expect("a client-side route gets index.html");
        assert!(
            page.content_type.starts_with("text/html"),
            "{:?}",
            page.content_type
        );
        assert!(String::from_utf8_lossy(page.bytes).contains("<div id=\"root\""));
        assert!(lookup("/assets/nope-missing.js").is_none());
        assert!(
            lookup("/../../etc/passwd").is_none(),
            "no climbing out of the tree"
        );
    }

    #[test]
    fn hashed_assets_are_the_ones_marked_cacheable() {
        if !built() {
            return;
        }
        let index = lookup("index.html").expect("the page is there");
        assert!(!index.immutable, "index.html must not be cached");
        let text = String::from_utf8_lossy(index.bytes);
        let asset = text
            .split(['"', '\''])
            .find(|token| token.contains("assets/") && token.ends_with(".js"))
            .expect("the page references its bundle");
        // `base: "/ui/"` means the page references `/ui/assets/…`; the lookup takes the path
        // *under* `/ui/`, so the prefix comes off first.
        let name = asset.trim_start_matches("/ui/").trim_start_matches('/');
        let found = lookup(name).unwrap_or_else(|| panic!("{name} is referenced but not served"));
        assert!(found.immutable, "{name} should be cacheable");
    }
}
