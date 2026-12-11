use serde_json::{Value, json};

const DEFAULT_SKIP_DIRS: &[&str] = &[
    ".venv",
    "venv",
    "__pycache__",
    ".tox",
    ".nox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "node_modules",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".parcel-cache",
    "target",
    ".gradle",
    ".kotlin",
    "TestResults",
    "CMakeFiles",
    "DerivedData",
    ".build",
    ".terraform",
    ".dart_tool",
    ".pub-cache",
    "_build",
    "_opam",
    ".stack-work",
    "dist-newstyle",
    "elm-stuff",
];
// Match known layouts without hiding generic bin, build, dist or vendor trees.
const DEFAULT_SKIP_DIR_GLOBS: &[&str] = &[
    "cmake-build-*",
    "*.dSYM",
    ".angular/cache",
    "vendor/bundle",
    "vendor/composer",
    "bin/Debug/net*",
    "bin/Release/net*",
    "obj/Debug/net*",
    "obj/Release/net*",
    ".yarn/cache",
    ".yarn/unplugged",
];
const DEFAULT_SKIP_EXTENSIONS: &[&str] = &[
    "a", "aar", "appx", "beam", "class", "cma", "cmi", "cmo", "cmx", "dll", "dylib", "ear", "elc",
    "exe", "gcda", "gcno", "hi", "ilk", "ipch", "jar", "lib", "nupkg", "o", "obj", "pdb",
    "profdata", "profraw", "pyc", "pyd", "pyo", "rlib", "rmeta", "so", "war", "wasm", "whl", "zip",
];
const DEFAULT_SKIP_FILE_GLOBS: &[&str] = &[
    "CMakeCache.txt",
    "*.so.[0-9]*",
    "*.js.map",
    "*.cjs.map",
    "*.mjs.map",
    "*.css.map",
];
const MARKED_EXCLUSIONS: &[&str] = &[
    ":(top,exclude,glob,attr:linguist-generated)**/*",
    ":(top,exclude,glob,attr:linguist-generated=true)**/*",
    ":(top,exclude,glob,attr:linguist-vendored)**/*",
    ":(top,exclude,glob,attr:linguist-vendored=true)**/*",
];
const MAX_TOOL_EXTENSIONS: usize = 24;
const MAX_EXCLUSIONS: usize = 64;
const MAX_EXTENSION_BYTES: usize = 24;

pub(crate) struct Discovery {
    exclusions: Vec<String>,
}

impl Discovery {
    pub fn new(dirs: Option<&[String]>, extensions: Option<&[String]>) -> Result<Self, String> {
        if let Some(dirs) = dirs
            && (dirs.len() > MAX_EXCLUSIONS
                || dirs.iter().any(|name| {
                    name.len() > 64
                        || name.is_empty()
                        || matches!(name.as_str(), "." | "..")
                        || name.contains(['/', '\\', ':'])
                        || name.chars().any(char::is_control)
                }))
        {
            return Err(format!(
                "skip_dirs must contain at most {MAX_EXCLUSIONS} plain directory names of 1 to 64 bytes"
            ));
        }
        if let Some(extensions) = extensions {
            validate_extensions(extensions, MAX_EXCLUSIONS)
                .map_err(|error| format!("skip_extensions {error}"))?;
        }
        let directory_globs = dirs.is_none().then_some(DEFAULT_SKIP_DIR_GLOBS);
        let file_globs = extensions.is_none().then_some(DEFAULT_SKIP_FILE_GLOBS);
        let dirs = dirs.map_or_else(
            || DEFAULT_SKIP_DIRS.to_vec(),
            |dirs| dirs.iter().map(String::as_str).collect(),
        );
        let extensions = extensions.map_or_else(
            || DEFAULT_SKIP_EXTENSIONS.to_vec(),
            |extensions| extensions.iter().map(String::as_str).collect(),
        );
        let mut exclusions: Vec<String> = dirs
            .into_iter()
            .map(|dir| format!(":(top,exclude,icase,glob)**/{}/**", escape_glob(dir)))
            .chain(
                extensions
                    .into_iter()
                    .map(|extension| format!(":(top,exclude,icase,glob)**/*.{extension}")),
            )
            .collect();
        exclusions.extend(
            directory_globs
                .into_iter()
                .flatten()
                .map(|glob| format!(":(top,exclude,icase,glob)**/{glob}/**")),
        );
        exclusions.extend(
            file_globs
                .into_iter()
                .flatten()
                .map(|glob| format!(":(top,exclude,icase,glob)**/{glob}")),
        );
        exclusions.extend(MARKED_EXCLUSIONS.iter().map(|spec| (*spec).to_owned()));
        Ok(Self { exclusions })
    }

    pub fn pathspecs(
        &self,
        prefix: Option<&str>,
        extensions: &[String],
        include_excluded: bool,
    ) -> Result<Vec<String>, String> {
        validate_extensions(extensions, MAX_TOOL_EXTENSIONS)
            .map_err(|error| format!("extensions {error}"))?;
        let mut specs = Vec::new();
        if extensions.is_empty() {
            if let Some(prefix) = prefix {
                specs.push(format!(":(top,literal){prefix}"));
            }
        } else {
            let directory =
                prefix.map_or_else(String::new, |path| format!("{}/", escape_glob(path)));
            for extension in extensions {
                // Only the suffix is case-insensitive. Keep the caller's directory literal.
                let suffix = case_insensitive_glob(extension);
                specs.push(format!(":(top,glob){directory}**/*.{suffix}"));
            }
        }
        if !include_excluded {
            specs.extend(self.exclusions.iter().cloned());
        }
        Ok(specs)
    }
}

fn validate_extensions(extensions: &[String], max: usize) -> Result<(), String> {
    if extensions.len() > max
        || extensions.iter().any(|extension| {
            extension.is_empty()
                || extension.len() > MAX_EXTENSION_BYTES
                || !extension
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'+'))
        })
    {
        return Err(format!(
            "must contain at most {max} bare extensions of 1 to {MAX_EXTENSION_BYTES} ASCII letters, digits, underscores, hyphens or plus signs"
        ));
    }
    Ok(())
}

fn escape_glob(text: &str) -> String {
    let mut escaped = String::new();
    for c in text.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

fn case_insensitive_glob(extension: &str) -> String {
    let mut glob = String::new();
    for c in extension.chars() {
        if c.is_ascii_alphabetic() {
            glob.extend(['[', c.to_ascii_lowercase(), c.to_ascii_uppercase(), ']']);
        } else {
            glob.push(c);
        }
    }
    glob
}

pub(crate) fn extensions_schema() -> Value {
    json!({
        "type": "array",
        "maxItems": MAX_TOOL_EXTENSIONS,
        "items": { "type": "string", "pattern": "^[a-zA-Z0-9_+\\-]+$", "maxLength": MAX_EXTENSION_BYTES },
        "description": "Only include these case-insensitive file extensions without dots (for example [\"c\", \"h\", \"cpp\", \"hpp\"]). Omit for all eligible formats, including extensionless files."
    })
}

pub(crate) fn include_excluded_schema() -> Value {
    json!({
        "type": "boolean",
        "description": "Include normally skipped dependencies, generated files and build artifacts (default false)."
    })
}
