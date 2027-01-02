use std::path::{Path, PathBuf};

fn main() {
    // The release archive `axl-server`'s install hint names (src/cli/forward.rs).
    println!(
        "cargo:rustc-env=AXL_TARGET={}",
        std::env::var("TARGET").unwrap()
    );
    println!("cargo:rerun-if-changed=migrations");
    // Only the server embeds the React UI; the thin `axl` never looks for ui/dist.
    if std::env::var_os("CARGO_FEATURE_SERVER").is_some() {
        embed_react_ui();
    }
}

/// Copies the React bundle (`ui/dist`, built by `npm run build` in `ui/`) into `OUT_DIR/ui`
/// and writes `OUT_DIR/ui_files.rs`, the `(name, content type, bytes)` list
/// `src/ui/assets.rs` serves under `/ui/static/react/`. Without a bundle it embeds a stub
/// (`REACT_BUILT` is false, the shell says how to build it); with `AXL_REQUIRE_UI=1` a
/// missing bundle fails the build.
fn embed_react_ui() {
    println!("cargo:rerun-if-env-changed=AXL_REQUIRE_UI");
    println!("cargo:rerun-if-changed=ui/dist");
    let dist = Path::new("ui/dist");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("ui");
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    let built = dist.join("app.js").is_file() && dist.join("app.css").is_file();
    let require = std::env::var("AXL_REQUIRE_UI").is_ok_and(|v| v == "1");
    if !built && require {
        panic!(
            "AXL_REQUIRE_UI=1 but the React UI is not built (ui/dist/app.js and app.css): \
             run `npm ci && npm run build` in ui/"
        );
    }
    let mut files: Vec<String> = Vec::new();
    if built {
        let mut entries: Vec<_> = std::fs::read_dir(dist)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            // Vite's own index.html is the preview's shell; the server renders its own.
            .filter(|n| n != "index.html" && content_type(n).is_some())
            .collect();
        entries.sort();
        for name in entries {
            println!("cargo:rerun-if-changed=ui/dist/{name}");
            std::fs::copy(dist.join(&name), out.join(&name)).unwrap();
            files.push(name);
        }
    } else {
        std::fs::write(
            out.join("app.js"),
            "// React UI not built: run `just ui-check` or `npm run build` in ui/.\n",
        )
        .unwrap();
        std::fs::write(out.join("app.css"), "/* React UI not built */\n").unwrap();
        files = vec!["app.css".into(), "app.js".into()];
    }
    let mut code = format!(
        "/// Whether `ui/dist` was embedded (false: the stub).\npub const REACT_BUILT: bool = {built};\n\
         /// The React bundle: `(name, content type, bytes)`.\npub const REACT_FILES: &[(&str, &str, &[u8])] = &[\n"
    );
    for name in &files {
        code.push_str(&format!(
            "    (\"react/{name}\", {:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/ui/{name}\"))),\n",
            content_type(name).unwrap()
        ));
    }
    code.push_str("];\n");
    std::fs::write(
        PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("ui_files.rs"),
        code,
    )
    .unwrap();
}

/// The content type a bundle file is served with; `None` skips it (a source map, a license).
fn content_type(name: &str) -> Option<&'static str> {
    Some(match name.rsplit_once('.')?.1 {
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "woff2" => "font/woff2",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        _ => return None,
    })
}
