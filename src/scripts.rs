//! A repository's scripts: the JavaScript and TypeScript beside its Rust.

/// What a script's name ends in.
const EXTENSIONS: [&str; 8] = ["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"];

/// Directories holding other people's code.
const VENDORED: [&str; 3] = ["vendor", "node_modules", "third_party"];

/// The scripts among `files`, a repo's paths, that are its own to check: not
/// other people's (in a [`VENDORED`] directory, or minified), nor those of a
/// package npm builds, in the directory of a package.json or below it, which
/// that build checks.
pub fn own(files: &[String]) -> Vec<&str> {
    let packages: Vec<&str> = files
        .iter()
        .filter_map(|file| file.strip_suffix("package.json"))
        .filter(|dir| dir.is_empty() || dir.ends_with('/'))
        .collect();
    files
        .iter()
        .map(String::as_str)
        .filter(|file| {
            let mut dirs: Vec<&str> = file.split('/').collect();
            let name = dirs.pop().unwrap_or_default();
            let script = name
                .rsplit_once('.')
                .is_some_and(|(_, end)| EXTENSIONS.contains(&end))
                && !name.contains(".min.");
            script
                && !dirs.iter().any(|dir| VENDORED.contains(dir))
                && !packages.iter().any(|dir| file.starts_with(dir))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(files: &[&str]) -> Vec<String> {
        let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
        own(&files).into_iter().map(str::to_owned).collect()
    }

    #[test]
    fn a_page_s_scripts_are_the_repo_s_own() {
        assert_eq!(
            found(&["Cargo.toml", "src/main.rs", "src/web/app.js", "tools/ui.ts"]),
            ["src/web/app.js", "tools/ui.ts"]
        );
        // Not by the letters alone.
        assert_eq!(found(&["docs/js", "a.json", "b.css"]), Vec::<String>::new());
    }

    #[test]
    fn other_people_s_and_npm_s_are_not() {
        assert_eq!(
            found(&[
                "web/vendor/pdfjs/pdf.mjs",
                "web/pdf.min.js",
                "site/package.json",
                "site/src/main.ts",
                "site-old/main.ts",
                "my-package.json",
            ]),
            ["site-old/main.ts"]
        );
        assert_eq!(found(&["package.json", "a/b.js"]), Vec::<String>::new());
    }
}
