use std::env;
use std::fs;
use std::path::Path;

fn main() {
    let manifest = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).to_path_buf();
    let cities = manifest.join("../../assets/data/cities.json");
    let polygons = manifest.join("../../assets/data/polygons.json");
    println!("cargo:rerun-if-changed={}", cities.display());
    println!("cargo:rerun-if-changed={}", polygons.display());

    let cities_hash = hash_file(&cities);
    let polygons_hash = hash_file(&polygons);

    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("integrity.rs");
    fs::write(
        out,
        format!(
            "pub const CITIES_SHA256: &str = \"{cities_hash}\";\n\
             pub const POLYGONS_SHA256: &str = \"{polygons_hash}\";\n"
        ),
    )
    .unwrap();

    slint_build::compile("ui/app.slint").expect("slint");
}

fn hash_file(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|e| {
        panic!("missing bundled asset {}: {e}", path.display());
    });
    let mut hasher = sha2::Sha256::new();
    use sha2::Digest;
    hasher.update(&bytes);
    hex::encode(hasher.finalize())
}
