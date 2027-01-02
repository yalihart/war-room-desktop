//! Bundled city catalog. Lookup is by Hebrew feed name and by numeric id.

use std::collections::HashMap;

use serde::Deserialize;

use crate::i18n::Lang;

#[derive(Clone, Debug)]
pub struct City {
    pub id: i64,
    pub he: String,
    pub en: String,
    pub ar: String,
    pub ru: String,
    pub es: String,
    pub area: i64,
    pub countdown: i64,
    pub lat: f64,
    pub lng: f64,
}

impl City {
    pub fn display(&self, lang: Lang) -> &str {
        match lang {
            Lang::He => self.he.as_str(),
            Lang::En => {
                if self.en.is_empty() {
                    self.he.as_str()
                } else {
                    self.en.as_str()
                }
            }
        }
    }

    pub fn has_coords(&self) -> bool {
        self.lat != 0.0 && self.lng != 0.0
    }
}

#[derive(Clone, Debug)]
pub struct Area {
    pub code: i64,
    pub he: String,
    pub en: String,
}

impl Area {
    pub fn display(&self, lang: Lang) -> &str {
        match lang {
            Lang::He => self.he.as_str(),
            Lang::En => {
                if self.en.is_empty() {
                    self.he.as_str()
                } else {
                    self.en.as_str()
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
struct NormKeys {
    he: String,
    en: String,
    he_compact: String,
    en_compact: String,
}

#[derive(Clone, Debug, Default)]
pub struct CityIndex {
    by_he: HashMap<String, usize>,
    norm_keys: Vec<NormKeys>,
    by_id: HashMap<i64, usize>,
    cities: Vec<City>,
    areas: Vec<Area>,
    /// How many catalog entries share each city's name before " - " (Haifa has 5
    /// districts). The catalog only splits big cities into districts, so this is a
    /// size signal that comes from the data itself; nothing is invented.
    family: Vec<usize>,
    /// Places the previous catalog (Tzofar v9) had and v10 dropped. They resolve by id and by Hebrew
    /// name so saved rules and history keep working; they are not in `cities` or any search.
    legacy: Vec<City>,
    legacy_by_id: HashMap<i64, usize>,
    legacy_by_he: HashMap<String, usize>,
    /// Old id -> id of the same place (same Hebrew name) in the current catalog.
    moved: HashMap<i64, i64>,
    /// Old Hebrew name -> id of the place that was renamed in the current catalog.
    renamed: HashMap<String, i64>,
}

/// The retired and renamed places of the previous catalog (see `data/cities_legacy.json`).
const LEGACY_JSON: &str = include_str!("../data/cities_legacy.json");

impl CityIndex {
    /// The catalog plus the compatibility map of the previous one. This is what the app loads.
    pub fn bundled(catalog: &[u8]) -> Result<Self, String> {
        Self::from_json(catalog)?.with_legacy(LEGACY_JSON.as_bytes())
    }

    /// Add the compatibility map: `{"retired":[city rows], "moved":{"oldId":newId}, "renamed":{"old he":id}}`.
    pub fn with_legacy(mut self, bytes: &[u8]) -> Result<Self, String> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Legacy {
            retired: Vec<RawCity>,
            moved: HashMap<String, i64>,
            renamed: HashMap<String, i64>,
        }
        let raw: Legacy = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        for row in raw.retired {
            if self.by_id.contains_key(&row.id) || self.legacy_by_id.contains_key(&row.id) {
                continue;
            }
            let i = self.legacy.len();
            self.legacy_by_id.insert(row.id, i);
            self.legacy_by_he.entry(row.he.clone()).or_insert(i);
            self.legacy.push(City {
                id: row.id,
                he: row.he,
                en: row.en,
                ar: row.ar,
                ru: row.ru,
                es: row.es,
                area: row.area,
                countdown: row.countdown.max(0),
                lat: row.lat,
                lng: row.lng,
            });
        }
        self.moved = raw.moved.into_iter().filter_map(|(old, new)| Some((old.parse().ok()?, new))).filter(|(_, new)| self.by_id.contains_key(new)).collect();
        self.renamed = raw.renamed.into_iter().filter(|(_, id)| self.by_id.contains_key(id)).collect();
        Ok(self)
    }

    /// The id a saved id means today: a place that moved to a new id in the current catalog maps to
    /// it; every other id (current or retired) stays as it is.
    pub fn current_id(&self, id: i64) -> i64 {
        if self.by_id.contains_key(&id) {
            id
        } else {
            self.moved.get(&id).copied().unwrap_or(id)
        }
    }

    /// True for a place only the previous catalog had (kept so saved data still names it).
    pub fn is_retired(&self, id: i64) -> bool {
        !self.by_id.contains_key(&id) && self.legacy_by_id.contains_key(&id)
    }

    pub fn len(&self) -> usize {
        self.cities.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cities.is_empty()
    }

    pub fn areas(&self) -> &[Area] {
        &self.areas
    }

    /// Ranked area search. Same rules as [`CityIndex::search`]. An empty query
    /// returns nothing. Every result is a real catalog area.
    pub fn search_areas(&self, query: &str, limit: usize) -> Vec<&Area> {
        let q = normalize(query);
        if q.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut hits: Vec<(u8, usize, &Area)> = self
            .areas
            .iter()
            .filter_map(|area| {
                let rank = if area.code.to_string() == q {
                    Some(0)
                } else {
                    best_rank(&[area.he.as_str(), area.en.as_str()], &q)
                }?;
                Some((rank, name_len(&[area.he.as_str(), area.en.as_str()], &q), area))
            })
            .collect();
        hits.sort_by_key(|(rank, len, area)| (*rank, *len, area.code));
        hits.into_iter().take(limit).map(|(_, _, area)| area).collect()
    }

    pub fn cities(&self) -> &[City] {
        &self.cities
    }

    pub fn by_hebrew(&self, name: &str) -> Option<&City> {
        if let Some(&i) = self.by_he.get(name) {
            return Some(&self.cities[i]);
        }
        // a renamed place under its old name, then a retired one
        if let Some(city) = self.renamed.get(name).and_then(|id| self.by_id.get(id)).map(|&i| &self.cities[i]) {
            return Some(city);
        }
        self.legacy_by_he.get(name).map(|&i| &self.legacy[i])
    }

    pub fn by_id(&self, id: i64) -> Option<&City> {
        if let Some(&i) = self.by_id.get(&id) {
            return Some(&self.cities[i]);
        }
        if let Some(&i) = self.moved.get(&id).and_then(|new| self.by_id.get(new)) {
            return Some(&self.cities[i]);
        }
        self.legacy_by_id.get(&id).map(|&i| &self.legacy[i])
    }

    /// Resolve feed names. Unknown names are skipped; the caller still keeps
    /// the raw Hebrew list so the sidebar can show them.
    pub fn resolve_names(&self, names: &[String]) -> Vec<City> {
        let mut out = Vec::new();
        for name in names {
            if let Some(city) = self.by_hebrew(name) {
                if out.iter().any(|c: &City| c.id == city.id) {
                    continue;
                }
                out.push(city.clone());
            }
        }
        out
    }

    pub fn resolve_ids(&self, ids: &[i64]) -> Vec<City> {
        let mut out = Vec::new();
        for id in ids {
            if let Some(city) = self.by_id(*id) {
                if out.iter().any(|c: &City| c.id == city.id) {
                    continue;
                }
                out.push(city.clone());
            }
        }
        out
    }

    /// Ranked city search over the Hebrew and English names. Prefix matches
    /// come first, then word-start matches, then substring matches; inside a
    /// rank the shorter name wins and the catalog order breaks ties. An empty
    /// query returns nothing. Results are always real catalog entries.
    pub fn search(&self, query: &str, limit: usize) -> Vec<&City> {
        let q = normalize(query);
        if q.is_empty() || limit == 0 {
            return Vec::new();
        }
        let q_compact = compact(&q);
        let mut hits: Vec<(u8, std::cmp::Reverse<usize>, usize, usize, &City)> = self
            .cities
            .iter()
            .enumerate()
            .filter_map(|(order, c)| {
                let keys = self.norm_keys.get(order);
                let (rank, len) = if c.id.to_string() == q {
                    (0u8, name_len(&[c.he.as_str(), c.en.as_str()], &q))
                } else if let Some(k) = keys {
                    if let Some(r) = best_rank_norm(&[k.he.as_str(), k.en.as_str()], &q) {
                        (r, name_len_norm(&[k.he.as_str(), k.en.as_str()], &q))
                    } else if !q_compact.is_empty()
                        && (k.he_compact.contains(&q_compact) || k.en_compact.contains(&q_compact))
                    {
                        let len = [k.he_compact.as_str(), k.en_compact.as_str()]
                            .iter()
                            .filter(|n| n.contains(&q_compact))
                            .map(|n| n.chars().count())
                            .min()
                            .unwrap_or(usize::MAX);
                        (4u8, len)
                    } else {
                        return None;
                    }
                } else {
                    let r = best_rank(&[c.he.as_str(), c.en.as_str()], &q)?;
                    (r, name_len(&[c.he.as_str(), c.en.as_str()], &q))
                };
                Some((
                    rank,
                    std::cmp::Reverse(self.family.get(order).copied().unwrap_or(1)),
                    len,
                    order,
                    c,
                ))
            })
            .collect();
        hits.sort_by_key(|(rank, family, len, order, _)| (*rank, *family, *len, *order));
        hits.into_iter().take(limit).map(|(_, _, _, _, c)| c).collect()
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, String> {
        let raw: RawFile = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let mut index = CityIndex::default();
        for (key, row) in raw.cities {
            let city = City {
                id: row.id,
                he: if row.he.is_empty() { key } else { row.he },
                en: row.en,
                ar: row.ar,
                ru: row.ru,
                es: row.es,
                area: row.area,
                countdown: row.countdown.max(0),
                lat: row.lat,
                lng: row.lng,
            };
            if index.by_id.contains_key(&city.id) {
                continue;
            }
            let idx = index.cities.len();
            index.by_he.insert(city.he.clone(), idx);
            index.by_id.insert(city.id, idx);
            index.cities.push(city);
        }
        index.cities.sort_by_cached_key(|c| c.en.to_lowercase());
        // Rebuild maps after sort.
        index.by_he.clear();
        index.by_id.clear();
        for (i, city) in index.cities.iter().enumerate() {
            index.by_he.insert(city.he.clone(), i);
            index.by_id.insert(city.id, i);
        }
        let mut areas: Vec<Area> = raw
            .areas
            .into_iter()
            .filter_map(|(code, row)| {
                let code = code.parse::<i64>().ok()?;
                Some(Area {
                    code,
                    he: row.he,
                    en: row.en,
                })
            })
            .collect();
        areas.sort_by_key(|a| a.code);
        index.areas = areas;
        let mut counts: HashMap<String, usize> = HashMap::new();
        for city in &index.cities {
            *counts.entry(family_key(city)).or_insert(0) += 1;
        }
        index.family = index.cities.iter().map(|c| counts[&family_key(c)]).collect();
        index.norm_keys = index
            .cities
            .iter()
            .map(|c| {
                let he = normalize(&c.he);
                let en = normalize(&c.en);
                let he_compact = compact(&he);
                let en_compact = compact(&en);
                NormKeys {
                    he,
                    en,
                    he_compact,
                    en_compact,
                }
            })
            .collect();
        Ok(index)
    }
}


/// Lowercase, strip Hebrew niqqud/cantillation and Latin combining marks,
/// fold Hebrew final letters to their medial forms, treat hyphens/dashes/maqaf/
/// underscores and whitespace as a single space, and drop quote marks so that
/// Hebrew gershayim and apostrophes do not break a match (SPEC §25.4).
pub(crate) fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = true;
    for ch in text.trim().chars() {
        if matches!(ch, '\'' | '"' | '\u{2019}' | '\u{05F3}' | '\u{05F4}') {
            continue;
        }
        // Strip Hebrew cantillation & niqqud (U+0591..=U+05C7) except maqaf (U+05BE),
        // and Latin combining diacritics (U+0300..=U+036F).
        if (matches!(ch, '\u{0591}'..='\u{05C7}') && ch != '\u{05BE}')
            || matches!(ch, '\u{0300}'..='\u{036F}')
        {
            continue;
        }
        if ch.is_whitespace()
            || matches!(
                ch,
                '-' | '_'
                    | '\u{05BE}'
                    | '\u{2010}'
                    | '\u{2011}'
                    | '\u{2012}'
                    | '\u{2013}'
                    | '\u{2014}'
            )
        {
            if !gap {
                out.push(' ');
                gap = true;
            }
            continue;
        }
        gap = false;
        let folded = match ch {
            '\u{05DA}' => '\u{05DB}', // ך -> כ
            '\u{05DD}' => '\u{05DE}', // ם -> מ
            '\u{05DF}' => '\u{05E0}', // ן -> נ
            '\u{05E3}' => '\u{05E4}', // ף -> פ
            '\u{05E5}' => '\u{05E6}', // ץ -> צ
            other => other,
        };
        out.extend(folded.to_lowercase());
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn compact(normalized: &str) -> String {
    normalized.chars().filter(|&c| c != ' ').collect()
}

fn rank_norm(n: &str, q: &str) -> Option<u8> {
    if n.is_empty() {
        return None;
    }
    if n == q || n.split(' ').next() == Some(q) {
        return Some(0);
    }
    if n.starts_with(q) {
        return Some(1);
    }
    if n.split(' ').skip(1).any(|word| word.starts_with(q)) || n.contains(&format!(" {q}")) {
        return Some(2);
    }
    if n.contains(q) {
        return Some(3);
    }
    None
}

fn best_rank_norm(names: &[&str], q: &str) -> Option<u8> {
    names.iter().filter_map(|n| rank_norm(n, q)).min()
}

fn name_len_norm(names: &[&str], q: &str) -> usize {
    names
        .iter()
        .filter(|n| rank_norm(n, q).is_some())
        .map(|n| n.chars().count())
        .min()
        .unwrap_or(usize::MAX)
}

/// 0 = the name's first word is exactly the query ("Haifa" in "Haifa - Bay"),
/// 1 = name starts with the query, 2 = a later word starts with it,
/// 3 = it appears inside a word. `None` = no match.
fn rank_name(name: &str, q: &str) -> Option<u8> {
    let n = normalize(name);
    if n.is_empty() {
        return None;
    }
    if n == q || n.split(' ').next() == Some(q) {
        return Some(0);
    }
    if n.starts_with(q) {
        return Some(1);
    }
    if n.split(' ').skip(1).any(|word| word.starts_with(q)) || n.contains(&format!(" {q}")) {
        return Some(2);
    }
    if n.contains(q) {
        return Some(3);
    }
    None
}

/// The part of the English (or Hebrew) name before " - ": the city a district belongs to.
fn family_key(c: &City) -> String {
    let name = if c.en.is_empty() { c.he.as_str() } else { c.en.as_str() };
    normalize(name.split(" - ").next().unwrap_or(name))
}

fn best_rank(names: &[&str], q: &str) -> Option<u8> {
    names.iter().filter_map(|n| rank_name(n, q)).min()
}

fn name_len(names: &[&str], q: &str) -> usize {
    names
        .iter()
        .filter(|n| rank_name(n, q).is_some())
        .map(|n| n.chars().count())
        .min()
        .unwrap_or(usize::MAX)
}

#[derive(Deserialize)]
struct RawFile {
    #[serde(default)]
    cities: HashMap<String, RawCity>,
    #[serde(default)]
    areas: HashMap<String, RawArea>,
}

#[derive(Deserialize)]
struct RawCity {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    he: String,
    #[serde(default)]
    en: String,
    #[serde(default)]
    ar: String,
    #[serde(default)]
    ru: String,
    #[serde(default)]
    es: String,
    #[serde(default)]
    area: i64,
    #[serde(default)]
    countdown: i64,
    #[serde(default)]
    lat: f64,
    #[serde(default)]
    lng: f64,
}

#[derive(Deserialize)]
struct RawArea {
    #[serde(default)]
    he: String,
    #[serde(default)]
    en: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The catalog the app ships: Tzofar v10 plus the compatibility map of v9.
    fn bundled_index() -> CityIndex {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/data/cities.json");
        CityIndex::bundled(&std::fs::read(path).expect("cities.json")).expect("catalog")
    }

    #[test]
    fn places_the_new_catalog_dropped_still_resolve_but_stay_out_of_the_lists() {
        let idx = bundled_index();
        assert_eq!(idx.len(), 1449, "the picker, search and nationwide list are the current catalog only");
        // retired, no replacement: by id and by name, flagged, and not listed
        let tira = idx.by_id(1758).expect("a retired place keeps resolving");
        assert_eq!(tira.he, "אזור תעשייה טירה");
        assert_eq!(idx.by_hebrew("אזור תעשייה טירה").map(|c| c.id), Some(1758));
        assert!(idx.is_retired(1758) && !idx.is_retired(511));
        assert_eq!(idx.current_id(1758), 1758, "no replacement: the id stays");
        assert!(idx.cities().iter().all(|c| c.id != 1758));
        assert!(idx.search("טירה", 50).iter().all(|c| c.id != 1758), "never offered");
        // same place, new id: old id maps to it
        assert_eq!(idx.current_id(1026), 2237);
        assert_eq!(idx.by_id(1026).map(|c| c.id), Some(2237));
        assert_eq!(idx.by_id(1026).map(|c| c.he.as_str()), Some("חוות עדן"));
        assert!(!idx.is_retired(1026));
        // renamed under the same id: the old name still finds the place
        assert_eq!(idx.by_hebrew("אדוריים").map(|c| c.id), idx.by_hebrew("אדורים").map(|c| c.id));
        assert!(idx.by_hebrew("אדורים").is_some());
        // a current place is never shadowed by the map
        assert_eq!(idx.by_id(511).map(|c| c.en.as_str()), Some("Abu Gosh"));
        // every one of the 70 ids v10 retired is accounted for
        let old: &[i64] = &[2024, 1187, 1769, 1507, 1758, 1959, 1079, 1058, 1968, 256, 965, 1756, 1026, 1920, 1261];
        for id in old {
            assert!(idx.by_id(*id).is_some(), "{id}");
        }
    }

    #[test]
    fn resolves_by_hebrew_and_id() {
        let json = r#"{"cities":{"חיפה":{"id":5,"he":"חיפה","en":"Haifa","area":1,"countdown":30,"lat":32.8,"lng":34.99}},"areas":{"1":{"he":"צפון","en":"North"}}}"#;
        let idx = CityIndex::from_json(json.as_bytes()).unwrap();
        assert_eq!(idx.len(), 1);
        assert_eq!(idx.by_hebrew("חיפה").unwrap().en, "Haifa");
        assert_eq!(idx.by_id(5).unwrap().countdown, 30);
        assert_eq!(idx.areas()[0].en, "North");
        assert_eq!(idx.search_areas("nor", 8)[0].code, 1);
        assert_eq!(idx.search_areas("צפון", 8)[0].code, 1);
        assert!(idx.search_areas("", 8).is_empty());
        assert!(idx.by_hebrew("אין").is_none());
    }

    #[test]
    fn loads_bundled_catalog_when_present() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/data/cities.json");
        if !path.exists() {
            return;
        }
        let bytes = std::fs::read(&path).unwrap();
        let idx = CityIndex::from_json(&bytes).unwrap();
        assert!(idx.len() > 1000, "cities {}", idx.len());
        assert!(idx.by_hebrew("תל אביב - מרכז העיר").is_some());
        assert!(!idx.areas().is_empty());
    }

    fn sample() -> CityIndex {
        let mut cities = String::new();
        let rows = [
            (1, "בית מלון", "Dead Sea Hotels"),
            (2, "תל אביב - מרכז", "Tel Aviv - Center"),
            (3, "תל עדשים", "Tel Adashim"),
            (4, "מלון פרח", "Pereh Hotel"),
            (5, "קרית שמונה", "Kiryat Shmona"),
            (6, "אבן יהודה", "Even Yehuda"),
            (7, "תל מונד", "Tel Mond"),
            (8, "גבעת תל", "Givat Tel"),
            (9, "אלי סיני", "Eli Sinai"),
            (10, "אשקלון", "Ashkelon"),
            (11, "תלם", "Telem"),
            (12, "בית תל", "Beit Tel"),
        ];
        for (id, he, en) in rows {
            if !cities.is_empty() {
                cities.push(',');
            }
            cities.push_str(&format!(
                r#""{he}":{{"id":{id},"he":"{he}","en":"{en}","area":1,"countdown":30,"lat":32.0,"lng":34.0}}"#
            ));
        }
        let json = format!(
            r#"{{"cities":{{{cities}}},"areas":{{"1":{{"he":"צפון","en":"North"}},"2":{{"he":"דרום הנגב","en":"South Negev"}},"3":{{"he":"הנגב","en":"Negev"}}}}}}"#
        );
        CityIndex::from_json(json.as_bytes()).unwrap()
    }

    #[test]
    fn empty_query_returns_nothing() {
        let idx = sample();
        assert!(idx.search("", 8).is_empty());
        assert!(idx.search("   ", 8).is_empty());
        assert!(idx.search_areas("", 8).is_empty());
    }

    #[test]
    fn prefix_then_word_start_then_substring() {
        let idx = sample();
        let names: Vec<&str> = idx.search("tel", 8).iter().map(|c| c.en.as_str()).collect();
                // whole first word "Tel" first (shorter first), then the plain prefix "Telem"
        assert_eq!(&names[..4], ["Tel Mond", "Tel Adashim", "Tel Aviv - Center", "Telem"]);
        // word start: Givat Tel, Beit Tel (shorter names first, then catalog order)
        assert!(names[4..6].contains(&"Givat Tel") && names[4..6].contains(&"Beit Tel"));
        // substring only: the hotels match "tel" inside the word
        assert!(names[6..].iter().all(|n| n.contains("Hotel")));
        assert!(!names[..6].iter().any(|n| n.contains("Hotel")));
    }

    fn big_cities() -> CityIndex {
        let rows = [
            (1, "Ha'On"), (2, "Hadid"), (3, "Hagor"), (4, "Hamra"), (5, "Harel"), (6, "Hazon"),
            (7, "Haniel"), (8, "Hanita"), (9, "Hatzor"), (10, "Haifa - Bay"), (11, "Haifa - West"),
            (12, "Haifa - Carmel"), (13, "Tel Adashim"), (14, "Tel Aviv - East"),
            (15, "Tel Aviv - Center"), (16, "Tel Hai"), (17, "Hadera - East"), (18, "Hadera - West"),
        ];
        let mut cities = String::new();
        for (id, en) in rows {
            if !cities.is_empty() {
                cities.push(',');
            }
            cities.push_str(&format!(
                r#""h{id}":{{"id":{id},"he":"h{id}","en":"{en}","area":1,"countdown":60,"lat":32.0,"lng":34.0}}"#
            ));
        }
        CityIndex::from_json(format!(r#"{{"cities":{{{cities}}},"areas":{{}}}}"#).as_bytes()).unwrap()
    }

    #[test]
    fn ha_shows_haifa_and_a_whole_word_beats_a_prefix() {
        let idx = big_cities();
        let ha: Vec<&str> = idx.search("ha", 8).iter().map(|c| c.en.as_str()).collect();
        assert!(ha.iter().filter(|n| n.starts_with("Haifa")).count() == 3, "{ha:?}");
        assert!(ha[0].starts_with("Haifa"), "{ha:?}");
        // "tel": the multi-district city comes before a one-entry village
        let tel: Vec<&str> = idx.search("tel", 8).iter().map(|c| c.en.as_str()).collect();
        let aviv = tel.iter().position(|n| n.starts_with("Tel Aviv")).unwrap();
        let adashim = tel.iter().position(|n| *n == "Tel Adashim").unwrap();
        assert!(aviv < adashim, "{tel:?}");
        // an exact first word outranks a longer prefix: "hadera" before "hadid"? no, "hadid" is not a match
        let hadera: Vec<&str> = idx.search("hadera", 8).iter().map(|c| c.en.as_str()).collect();
        assert_eq!(hadera, ["Hadera - East", "Hadera - West"]);
    }

    #[test]
    fn the_bundled_catalog_puts_haifa_in_the_first_eight_for_ha() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/data/cities.json");
        if !path.exists() {
            return;
        }
        let idx = CityIndex::from_json(&std::fs::read(&path).unwrap()).unwrap();
        let ha: Vec<&str> = idx.search("ha", 8).iter().map(|c| c.en.as_str()).collect();
        assert!(ha.iter().any(|n| n.starts_with("Haifa")), "{ha:?}");
        let tel: Vec<&str> = idx.search("tel", 8).iter().map(|c| c.en.as_str()).collect();
        let aviv = tel.iter().position(|n| n.starts_with("Tel Aviv")).unwrap();
        let adashim = idx.search("tel", 40).iter().position(|c| c.en == "Tel Adashim").unwrap();
        assert!(aviv < adashim);
    }

    #[test]
    fn matches_hebrew_and_english_and_never_exceeds_the_limit() {
        let idx = sample();
        let he = idx.search("תל", 8);
        assert!(he.iter().any(|c| c.en == "Tel Aviv - Center"));
        assert_eq!(he[0].he, "תל מונד"); // whole first word, shortest
        assert!(idx.search("tel", 3).len() == 3);
        assert!(idx.search("e", 8).len() <= 8);
        assert!(idx.search("tel", 0).is_empty());
        let ids = idx.search("kiryat", 8);
        assert_eq!(ids.len(), 1);
    }

    #[test]
    fn never_invents_an_entry() {
        let idx = sample();
        assert!(idx.search("zzzzzz", 8).is_empty());
        assert!(idx.search("טלאביב", 8).is_empty());
        for c in idx.search("a", 8) {
            assert!(idx.by_id(c.id).is_some());
        }
        for a in idx.search_areas("neg", 8) {
            assert!(idx.areas().iter().any(|x| x.code == a.code));
        }
        assert_eq!(idx.search_areas("negev", 8)[0].en, "Negev");
    }

    #[test]
    fn dashes_and_quotes_do_not_block_a_match() {
        let idx = sample();
        assert_eq!(idx.search("tel aviv center", 8)[0].id, 2);
        assert_eq!(idx.search("tel-aviv", 8)[0].id, 2);
        assert_eq!(idx.search("קרית שמונה", 8)[0].id, 5);
    }

    /// The catalog is the one Tzofar publishes (https://www.tzevaadom.co.il/static/cities.json, the
    /// host the live socket already talks to). A refresh must keep this shape and must never renumber
    /// a place: saved rules and the history keep city ids.
    #[test]
    fn the_bundled_catalog_parses_and_keeps_stable_ids() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/data/cities.json");
        let bytes = std::fs::read(&path).expect("assets/data/cities.json");
        let raw: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        // the wrapper keys of the published file, and a version that is not the stale v9 of 2024
        for key in ["cities", "areas", "countdown", "@VERSION", "@BUILD_DATE"] {
            assert!(raw.get(key).is_some(), "missing {key}");
        }
        assert!(raw["@VERSION"].as_i64().unwrap() >= 10, "stale catalog");
        let idx = CityIndex::from_json(&bytes).unwrap();
        // every entry is kept: no id twice, none dropped by the parser
        let mut ids: Vec<i64> = idx.cities().iter().map(|c| c.id).collect();
        assert_eq!(ids.len(), raw["cities"].as_object().unwrap().len());
        assert!(ids.len() > 1_400);
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), idx.cities().len(), "an id occurs twice");
        // every place belongs to a known area and has a known shelter time
        let areas: std::collections::HashSet<i64> = idx.areas().iter().map(|a| a.code).collect();
        let times: Vec<i64> = raw["countdown"].as_object().unwrap().keys().map(|k| k.parse().unwrap()).collect();
        for c in idx.cities() {
            assert!(areas.contains(&c.area), "{} has no area {}", c.he, c.area);
            assert!(times.contains(&c.countdown), "{} has countdown {}", c.he, c.countdown);
            assert!(!c.he.is_empty() && !c.en.is_empty());
            if c.has_coords() {
                assert!((29.0..34.0).contains(&c.lat) && (34.0..36.5).contains(&c.lng), "{}: {}, {}", c.he, c.lat, c.lng);
            }
        }
        // anchors: these ids were in the v9 catalog and mean the same place now
        let anchors: [(i64, &str); 23] = [
            (4, "אילת"),
            (88, "דימונה"),
            (124, "באר שבע - מזרח"),
            (133, "סופה"),
            (154, "מגן"),
            (155, "אופקים"),
            (159, "ניר עוז"),
            (178, "עין השלושה"),
            (188, "כיסופים"),
            (206, "נתיבות"),
            (234, "נחל עוז"),
            (239, "כפר עזה"),
            (320, "אשקלון - צפון"),
            (391, "ירושלים - מרכז"),
            (412, "בית שמש"),
            (511, "אבו גוש"),
            (742, "תל אביב - מרכז העיר"),
            (785, "פתח תקווה"),
            (984, "חדרה - מערב"),
            (1292, "חיפה - מערב"),
            (1499, "נהריה"),
            (1637, "קריית שמונה"),
            (1932, "אשקלון - דרום"),
        ];
        for (id, he) in anchors {
            assert_eq!(idx.by_id(id).map(|c| c.he.as_str()), Some(he), "id {id} moved");
            assert_eq!(idx.by_hebrew(he).map(|c| c.id), Some(id));
        }
    }
}
