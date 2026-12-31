use regex::Regex;
use std::collections::BTreeMap;
use std::sync::LazyLock;

static PRICE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,9}(?:\.\d{1,2})?)?-(\d{1,9}(?:\.\d{1,2})?)?$").unwrap());
static OPTIONS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{1,9}(,\d{1,9}){0,19}$").unwrap());

/// The filters of an address.
#[derive(Debug, Default, PartialEq)]
pub struct Filters {
    /// `color=49` or `color=49,50`
    pub options: Vec<(String, Vec<String>)>,
    /// `price=10-20`: from 10 to below 20
    pub price: Option<(Option<f64>, Option<f64>)>,
}

impl Filters {
    /// What is not a filter is left out.
    pub fn of(query: &BTreeMap<String, String>) -> Self {
        let mut found = Filters::default();
        for (code, value) in query {
            if code == "price" {
                if let Some(price) = PRICE
                    .captures(value)
                    .filter(|price| price.get(1).is_some() || price.get(2).is_some())
                {
                    let side = |number: usize| {
                        price
                            .get(number)
                            .and_then(|side| side.as_str().parse::<f64>().ok())
                    };
                    found.price = Some((
                        side(1),
                        side(2).map(|to| ((to - 0.01) * 100.0).round() / 100.0),
                    ));
                }
            } else if OPTIONS.is_match(value) {
                found
                    .options
                    .push((code.clone(), value.split(',').map(str::to_string).collect()));
            }
        }
        found
    }

    pub fn codes(&self) -> impl Iterator<Item = &str> {
        self.options
            .iter()
            .map(|(code, _)| code.as_str())
            .chain(self.price.map(|_| "price"))
    }
}

/// `?p=2`: a small whole number, or the default.
pub fn number(query: &BTreeMap<String, String>, name: &str, default: i64) -> i64 {
    match query.get(name) {
        Some(value)
            if !value.is_empty()
                && value.len() < 7
                && value.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            value.parse::<i64>().map_or(default, |number| number.max(1))
        }
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn filters_of_an_address() {
        let found = Filters::of(&query(&[
            ("color", "49,50"),
            ("price", "10-20"),
            ("p", "2"),
            ("q", "bag"),
            ("size", "1;drop"),
        ]));
        assert_eq!(
            found.options,
            [
                (
                    "color".to_string(),
                    vec!["49".to_string(), "50".to_string()]
                ),
                ("p".to_string(), vec!["2".to_string()])
            ]
        );
        assert_eq!(found.price, Some((Some(10.0), Some(19.99))));
        assert_eq!(
            Filters::of(&query(&[("price", "-50")])).price,
            Some((None, Some(49.99)))
        );
        assert_eq!(Filters::of(&query(&[("price", "-")])).price, None);
        assert_eq!(Filters::of(&query(&[("price", "cheap")])).price, None);
    }

    #[test]
    fn a_number_of_an_address() {
        let asked = query(&[
            ("p", "3"),
            ("zero", "0"),
            ("long", "1234567"),
            ("word", "two"),
            ("signed", "-1"),
        ]);
        assert_eq!(number(&asked, "p", 1), 3);
        assert_eq!(number(&asked, "zero", 5), 1);
        assert_eq!(
            [
                number(&asked, "long", 5),
                number(&asked, "word", 5),
                number(&asked, "signed", 5),
                number(&asked, "none", 5)
            ],
            [5; 4]
        );
    }
}
