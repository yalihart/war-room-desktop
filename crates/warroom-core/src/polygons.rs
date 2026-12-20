//! City boundary rings. Coordinates are `[lat, lng]` as shipped by Tzofar.
//! A bad ring is skipped. The rest of the file still loads.

use std::collections::HashMap;

#[derive(Clone, Debug, Default)]
pub struct PolygonSet {
    rings: HashMap<i64, Vec<(f64, f64)>>,
}

impl PolygonSet {
    pub fn len(&self) -> usize {
        self.rings.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rings.is_empty()
    }

    /// Every place that has a ring, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (i64, &[(f64, f64)])> {
        self.rings.iter().map(|(id, r)| (*id, r.as_slice()))
    }

    pub fn ring(&self, city_id: i64) -> Option<&[(f64, f64)]> {
        self.rings.get(&city_id).map(|r| r.as_slice())
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, String> {
        let raw: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let Some(obj) = raw.as_object() else {
            return Err("polygons file is not an object".into());
        };
        let mut rings = HashMap::new();
        for (key, value) in obj {
            let Ok(id) = key.parse::<i64>() else {
                continue;
            };
            let Some(points) = value.as_array() else {
                continue;
            };
            let mut ring = Vec::with_capacity(points.len());
            for pt in points {
                let Some(pair) = pt.as_array() else {
                    continue;
                };
                if pair.len() < 2 {
                    continue;
                }
                let (Some(lat), Some(lng)) = (pair[0].as_f64(), pair[1].as_f64()) else {
                    continue;
                };
                if lat.is_finite() && lng.is_finite() {
                    ring.push((lat, lng));
                }
            }
            if ring.len() >= 3 {
                rings.insert(id, ring);
            }
        }
        Ok(Self { rings })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_bad_rings() {
        let json = br#"{"4":[[29.5,34.9],[29.6,34.9],[29.55,35.0]],"x":[],"9":[[1,2]]}"#;
        let set = PolygonSet::from_json(json).unwrap();
        assert_eq!(set.len(), 1);
        assert_eq!(set.ring(4).unwrap().len(), 3);
    }

    #[test]
    fn loads_bundled_polygons_when_present() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/data/polygons.json");
        if !path.exists() {
            return;
        }
        let bytes = std::fs::read(&path).unwrap();
        let set = PolygonSet::from_json(&bytes).unwrap();
        assert!(set.len() > 1000, "rings {}", set.len());
    }
}
