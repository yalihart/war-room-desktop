//! Place lists for the rule editor and the simulator.
//!
//! A rule limits itself by cities OR by areas, never both. Lists travel to the
//! UI as comma separated strings; these helpers keep the string handling in one
//! tested place.

/// Append `id` unless it is already there. Returns the new list, or `None`
/// when nothing changed.
pub fn add_to_list(list: &str, id: &str) -> Option<String> {
    let id = id.trim();
    if id.is_empty() || list.split(',').any(|part| part.trim() == id) {
        return None;
    }
    let mut next: Vec<&str> = list.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    next.push(id);
    Some(next.join(","))
}

pub fn remove_from_list(list: &str, id: &str) -> String {
    list.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty() && *part != id.trim())
        .collect::<Vec<_>>()
        .join(",")
}

/// The picked places of one rule. Exactly one of the two lists can be non-empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Places {
    pub cities: String,
    pub areas: String,
    pub by_area: bool,
}

impl Places {
    /// Add a city. Returns false when it was already picked. Clears the areas.
    pub fn add_city(&mut self, id: &str) -> bool {
        match add_to_list(&self.cities, id) {
            Some(next) => {
                self.cities = next;
                self.areas.clear();
                self.by_area = false;
                true
            }
            None => false,
        }
    }

    /// Add an area. Returns false when it was already picked. Clears the cities.
    pub fn add_area(&mut self, code: &str) -> bool {
        match add_to_list(&self.areas, code) {
            Some(next) => {
                self.areas = next;
                self.cities.clear();
                self.by_area = true;
                true
            }
            None => false,
        }
    }

    /// The Cities / Areas choice. Switching clears the list that is left behind.
    pub fn switch_to(&mut self, by_area: bool) {
        self.by_area = by_area;
        if by_area {
            self.cities.clear();
        } else {
            self.areas.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adding_a_city_clears_the_areas() {
        let mut p = Places { cities: String::new(), areas: "3,4".into(), by_area: true };
        assert!(p.add_city("10"));
        assert_eq!(p, Places { cities: "10".into(), areas: String::new(), by_area: false });
        assert!(p.add_city("11"));
        assert_eq!(p.cities, "10,11");
        assert!(!p.add_city("10"), "a duplicate is ignored");
        assert_eq!(p.cities, "10,11");
    }

    #[test]
    fn adding_an_area_clears_the_cities() {
        let mut p = Places { cities: "10,11".into(), areas: String::new(), by_area: false };
        assert!(p.add_area("3"));
        assert_eq!(p, Places { cities: String::new(), areas: "3".into(), by_area: true });
    }

    #[test]
    fn switching_between_cities_and_areas_clears_the_other_list() {
        let mut p = Places { cities: "1,2".into(), areas: String::new(), by_area: false };
        p.switch_to(true);
        assert!(p.cities.is_empty() && p.areas.is_empty() && p.by_area);
        p.add_area("5");
        p.switch_to(false);
        assert!(p.areas.is_empty() && p.cities.is_empty() && !p.by_area);
        // never both, whatever the order of operations
        p.add_city("1");
        p.add_area("2");
        assert!(p.cities.is_empty() || p.areas.is_empty());
    }

    #[test]
    fn list_helpers_ignore_blanks_and_remove_exactly() {
        assert_eq!(add_to_list("", "7").as_deref(), Some("7"));
        assert_eq!(add_to_list("7", " ").as_deref(), None);
        assert_eq!(add_to_list("7, 8", "9").as_deref(), Some("7,8,9"));
        assert_eq!(remove_from_list("7,8,9", "8"), "7,9");
        assert_eq!(remove_from_list("7,18", "1"), "7,18");
    }
}
