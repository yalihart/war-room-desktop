//! City catalog and polygons are compiled into the binary so a swapped file
//! next to the executable cannot change what the alert path believes.
//! Tiles and per-city announcement clips stay on disk: they are large and optional.

pub const CITIES_JSON: &[u8] = include_bytes!("../../../assets/data/cities.json");
pub const POLYGONS_JSON: &[u8] = include_bytes!("../../../assets/data/polygons.json");

include!(concat!(env!("OUT_DIR"), "/integrity.rs"));

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}
