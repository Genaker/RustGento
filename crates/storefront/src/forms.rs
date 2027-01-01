//! Forms of the pages => what Magento gets. A mistake is said in words.
use crate::problem::{Done, Problem};
use magento::{json, Value};
use std::collections::BTreeMap;

pub type Form = BTreeMap<String, String>;

const LABELS: [(&str, &str); 7] = [
    ("firstname", "first name"),
    ("lastname", "last name"),
    ("postcode", "postal code"),
    ("telephone", "phone number"),
    ("email", "e-mail address"),
    ("region_id", "state"),
    ("sku", "product"),
];

fn wrong(name: &str) -> Problem {
    let label = LABELS
        .iter()
        .find(|(known, _)| *known == name)
        .map_or(name, |(_, label)| label);
    Problem::refused(format!("Check the {label}."))
}

/// A field that must be filled in.
pub fn text<'a>(form: &'a Form, name: &str, longest: usize) -> Done<&'a str> {
    optional(form, name, longest)?.ok_or_else(|| wrong(name))
}

pub fn optional<'a>(form: &'a Form, name: &str, longest: usize) -> Done<Option<&'a str>> {
    match form.get(name).map(|value| value.trim()) {
        None | Some("") => Ok(None),
        Some(value) if value.chars().count() <= longest => Ok(Some(value)),
        Some(_) => Err(wrong(name)),
    }
}

/// How many: at most 10000, and more than nothing unless `or_none`.
pub fn quantity(value: Option<&str>, or_none: bool) -> Done<f64> {
    let found = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or(Ok(1.0), str::parse::<f64>);
    match found {
        Ok(quantity)
            if quantity.is_finite()
                && quantity <= 10_000.0
                && (quantity > 0.0 || (or_none && quantity == 0.0)) =>
        {
            Ok(quantity)
        }
        _ => Err(wrong("quantity")),
    }
}

pub fn email(form: &Form) -> Done<&str> {
    let found = text(form, "email", 254)?;
    let is_address = found.split_once('@').is_some_and(|(name, host)| {
        !name.is_empty() && host.contains('.') && !found.contains(char::is_whitespace)
    });
    is_address.then_some(found).ok_or_else(|| wrong("email"))
}

/// The address as Magento's `CartAddressInput`.
pub fn address(form: &Form) -> Done<Value> {
    let country = text(form, "country", 2)?;
    if country.len() != 2 || !country.bytes().all(|letter| letter.is_ascii_uppercase()) {
        return Err(wrong("country"));
    }
    let mut address = json!({
        "firstname": text(form, "firstname", 255)?, "lastname": text(form, "lastname", 255)?, "street": [text(form, "street", 255)?],
        "city": text(form, "city", 255)?, "postcode": optional(form, "postcode", 20)?.unwrap_or(""), "telephone": text(form, "telephone", 50)?,
        "country_code": country, "save_in_address_book": false,
    });
    match (
        optional(form, "region_id", 9)?,
        optional(form, "region", 255)?,
    ) {
        (Some(id), _) => {
            address["region_id"] = id.parse::<i64>().map_err(|_| wrong("region_id"))?.into()
        }
        (None, Some(region)) => address["region"] = region.into(),
        (None, None) => {}
    }
    Ok(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> Form {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn said(problem: Problem) -> String {
        problem.to_string()
    }

    #[test]
    fn an_address_for_magento() {
        let filled = [
            ("firstname", " Ann "),
            ("lastname", "Lee"),
            ("street", "1 Main St"),
            ("city", "Austin"),
            ("telephone", "555"),
            ("country", "US"),
            ("region_id", "57"),
        ];
        let address_of =
            |changes: &[(&str, &str)]| address(&form(&[&filled[..], changes].concat()));
        let found = address_of(&[]).unwrap();
        assert_eq!(found["firstname"], "Ann");
        assert_eq!(found["street"], json!(["1 Main St"]));
        assert_eq!(
            (found["region_id"].clone(), found["postcode"].clone()),
            (json!(57), json!(""))
        );
        assert_eq!(
            address_of(&[("region_id", ""), ("region", "Kyiv")]).unwrap()["region"],
            "Kyiv"
        );
        assert_eq!(
            said(address_of(&[("country", "usa")]).unwrap_err()),
            "Check the country."
        );
        assert_eq!(
            said(address_of(&[("telephone", "")]).unwrap_err()),
            "Check the phone number."
        );
        assert_eq!(
            said(address_of(&[("region_id", "x")]).unwrap_err()),
            "Check the state."
        );
        assert_eq!(
            said(address_of(&[("city", &"a".repeat(256))]).unwrap_err()),
            "Check the city."
        );
    }

    #[test]
    fn how_many_and_to_whom() {
        assert_eq!(quantity(None, false).unwrap(), 1.0);
        assert_eq!(quantity(Some("2.5"), false).unwrap(), 2.5);
        assert_eq!(quantity(Some("0"), true).unwrap(), 0.0);
        for wrong in ["0", "-1", "10001", "many", "NaN", "inf"] {
            assert!(quantity(Some(wrong), false).is_err(), "{wrong}");
        }
        assert_eq!(
            email(&form(&[("email", "ann@shop.test")])).unwrap(),
            "ann@shop.test"
        );
        for wrong in ["ann", "@shop.test", "ann@shop", "ann lee@shop.test", ""] {
            assert!(email(&form(&[("email", wrong)])).is_err(), "{wrong}");
        }
    }
}
