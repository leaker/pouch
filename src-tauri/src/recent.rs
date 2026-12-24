//! The addresses typed into Pouch's prompts, for their dropdown.

use crate::storage;

const STORAGE_KEY: &str = "recent_urls";
/// More would turn the dropdown into a list to manage.
const LIMIT: usize = 20;

/// The addresses typed before, latest first.
pub(crate) fn urls() -> Vec<String> {
    storage::get(STORAGE_KEY).unwrap_or_default()
}

/// Put `url` at the top of them.
pub(crate) fn add(url: &str) {
    storage::set(STORAGE_KEY, &with_latest(urls(), url));
}

fn with_latest(mut urls: Vec<String>, latest: &str) -> Vec<String> {
    urls.retain(|known| known != latest);
    urls.insert(0, latest.to_owned());
    urls.truncate(LIMIT);
    urls
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(urls: &[&str]) -> Vec<String> {
        urls.iter()
            .fold(Vec::new(), |all, url| with_latest(all, url))
    }

    #[test]
    fn an_address_typed_again_moves_to_the_top() {
        assert_eq!(typed(&["a", "b", "c", "a"]), ["a", "c", "b"]);
    }

    #[test]
    fn only_the_latest_addresses_are_kept() {
        let all: Vec<String> = (0..LIMIT + 5).map(|i| i.to_string()).collect();
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        let kept = typed(&all);
        assert_eq!(kept.len(), LIMIT);
        assert_eq!((kept[0].as_str(), kept[LIMIT - 1].as_str()), ("24", "5"));
    }
}
