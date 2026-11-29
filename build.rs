fn main() {
    // The version Windows shows (file properties, manifest) must match Cargo.toml, or a release ships stale numbers.
    let v = env!("CARGO_PKG_VERSION");
    let dotted = format!("{v}.0");
    let commas = dotted.replace('.', ",");
    for (file, wanted) in [
        ("assets/clipper.rc", format!("FILEVERSION {commas}")),
        ("assets/clipper.rc", format!("\"FileVersion\", \"{v}\"")),
        ("assets/clipper.manifest", format!("version=\"{dotted}\"")),
    ] {
        println!("cargo:rerun-if-changed={file}");
        let text = std::fs::read_to_string(file).unwrap();
        assert!(
            text.contains(&wanted),
            "{file} must contain `{wanted}` (version {v} from Cargo.toml)"
        );
    }
    // Icons, the DPI-aware manifest and the version info Windows shows as the app name.
    embed_resource::compile("assets/clipper.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
