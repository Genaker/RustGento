//! The templates and the files of the theme. Those of your own folder come before ours, so a theme has only what it changes.
use crate::problem::Problem;
use minijinja::value::Rest;
use minijinja::{Environment, State, Value as Shown};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, RwLock};

macro_rules! own {
    ($folder:literal: $($name:literal),+) => { [$(($name, include_str!(concat!("../theme/", $folder, "/", $name)))),+] };
}

const TEMPLATES: [(&str, &str); 20] = own!("templates": "layout.html", "home.html", "category.html", "search.html", "product.html", "page.html",
    "error.html", "cart.html", "checkout.html", "payment.html", "success.html", "login.html", "register.html", "account.html",
    "parts/show.html", "parts/listing.html", "parts/logo.html", "parts/cart_link.html", "parts/regions.html", "parts/totals.html");
const FILES: [(&str, &str); 3] = own!("static": "shop.css", "shop.js", "htmx.min.js");
/// In an address a comma stays as it is: `color=49,50`.
const IN_ADDRESS: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b',')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// A file of the theme, with the mark that changes when the file does.
pub struct File {
    pub body: Vec<u8>,
    pub kind: &'static str,
    mark: String,
}

pub struct View {
    templates: Environment<'static>,
    files: Arc<HashMap<String, File>>,
    symbols: Arc<RwLock<HashMap<String, String>>>,
}

impl View {
    /// `theme`: a folder with `templates/` and `static/` of your own.
    pub fn new(theme: Option<&Path>) -> Result<Self, String> {
        let mut files: HashMap<String, File> = FILES
            .iter()
            .map(|(name, body)| (name.to_string(), file(name, body.as_bytes().to_vec())))
            .collect();
        let mut templates: HashMap<String, String> = TEMPLATES
            .iter()
            .map(|(name, text)| (name.to_string(), text.to_string()))
            .collect();
        if let Some(theme) = theme {
            for (name, body) in folder(&theme.join("static"), "")? {
                files.insert(name.clone(), file(&name, body));
            }
            for (name, body) in folder(&theme.join("templates"), "")? {
                templates.insert(
                    name,
                    String::from_utf8(body).map_err(|problem| problem.to_string())?,
                );
            }
        }
        let (files, symbols) = (
            Arc::new(files),
            Arc::new(RwLock::new(HashMap::<String, String>::new())),
        );
        let mut environment = Environment::new();
        environment.set_trim_blocks(true);
        environment.set_lstrip_blocks(true);
        for (name, text) in templates {
            environment
                .add_template_owned(name.clone(), text)
                .map_err(|problem| format!("{name}: {problem:#}"))?;
        }
        let known = symbols.clone();
        environment.add_filter("money", move |value: f64, currency: String| {
            let symbols = known.read().unwrap();
            money(
                value,
                symbols
                    .get(&currency)
                    .map_or(currency.as_str(), String::as_str),
            )
        });
        environment.add_filter("number", |value: f64| value.to_string());
        environment.add_filter("fixed", fixed);
        let served = files.clone();
        environment.add_function("static", move |name: String| match served.get(&name) {
            Some(file) => Ok(format!("/storefront/static/{name}?v={}", file.mark)),
            None => Err(minijinja::Error::new(
                minijinja::ErrorKind::InvalidOperation,
                format!("no file {name} in the theme"),
            )),
        });
        environment.add_function("address", address);
        Ok(View {
            templates: environment,
            files,
            symbols,
        })
    }

    pub fn render(&self, name: &str, values: &serde_json::Value) -> Result<String, Problem> {
        let template = self
            .templates
            .get_template(name)
            .map_err(|problem| Problem::NotAnswered(format!("{problem:#}")))?;
        template
            .render(values)
            .map_err(|problem| Problem::NotAnswered(format!("{name}: {problem:#}")))
    }

    pub fn file(&self, name: &str) -> Option<&File> {
        self.files.get(name)
    }

    /// The sign of a currency, for the `money` filter.
    pub fn learn(&self, currency: &str, symbol: &str) {
        if self
            .symbols
            .read()
            .unwrap()
            .get(currency)
            .map(String::as_str)
            != Some(symbol)
        {
            self.symbols
                .write()
                .unwrap()
                .insert(currency.to_string(), symbol.to_string());
        }
    }
}

fn file(name: &str, body: Vec<u8>) -> File {
    let kind = match name.rsplit('.').next().unwrap_or("") {
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    };
    let mark = Sha256::digest(&body)
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    File { body, kind, mark }
}

/// The files of a folder and of the folders in it: `parts/show.html`.
fn folder(path: &Path, prefix: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(path) else {
        return Ok(found);
    };
    for entry in entries.flatten() {
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if entry.path().is_dir() {
            found.extend(folder(&entry.path(), &format!("{name}/"))?);
        } else {
            found.push((
                name,
                std::fs::read(entry.path())
                    .map_err(|problem| format!("{}: {problem}", entry.path().display()))?,
            ));
        }
    }
    Ok(found)
}

/// `-$1,234.50`
pub fn money(value: f64, symbol: &str) -> String {
    let cents = (value.abs() * 100.0).round() as u64;
    let whole = (cents / 100).to_string();
    let mut grouped = String::new();
    for (place, digit) in whole.chars().enumerate() {
        if place > 0 && (whole.len() - place) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    format!(
        "{}{symbol}{grouped}.{:02}",
        if value < 0.0 && cents > 0 { "-" } else { "" },
        cents % 100
    )
}

/// `12.30`: the total as the order form sends it back.
pub fn fixed(value: f64) -> String {
    format!("{value:.2}")
}

/// This page with other parameters: a filter more, a filter less, another sort. `address("p", 2, "color", none)`
fn address(state: &State, changes: Rest<Shown>) -> String {
    let path = state
        .lookup("path")
        .and_then(|path| path.as_str().map(str::to_string))
        .unwrap_or_else(|| "/".into());
    let mut query = state
        .lookup("query")
        .and_then(|query| BTreeMap::<String, String>::deserialize(query).ok())
        .unwrap_or_default();
    query.remove("p");
    for change in changes.chunks(2) {
        let name = change[0].to_string();
        match change
            .get(1)
            .filter(|value| !value.is_none() && !value.is_undefined())
            .map(ToString::to_string)
        {
            Some(value) if !value.is_empty() => query.insert(name, value),
            _ => query.remove(&name),
        };
    }
    with_query(&path, &query)
}

pub fn with_query(path: &str, query: &BTreeMap<String, String>) -> String {
    let pairs: Vec<String> = query
        .iter()
        .map(|(name, value)| {
            format!(
                "{}={}",
                utf8_percent_encode(name, IN_ADDRESS),
                utf8_percent_encode(value, IN_ADDRESS)
            )
        })
        .collect();
    if pairs.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", pairs.join("&"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn money_has_a_sign_and_groups() {
        assert_eq!(money(1234.5, "$"), "$1,234.50");
        assert_eq!(money(-90.4, "$"), "-$90.40");
        assert_eq!(money(0.0, "€"), "€0.00");
        assert_eq!(money(1_000_000.0, "USD "), "USD 1,000,000.00");
        assert_eq!(money(-0.001, "$"), "$0.00");
        assert_eq!(fixed(12.3), "12.30");
    }

    #[test]
    fn every_template_of_the_theme_is_read() {
        let view = View::new(None).unwrap();
        for (name, _) in TEMPLATES {
            assert!(view.templates.get_template(name).is_ok(), "{name}");
        }
        assert!(view
            .file("shop.css")
            .is_some_and(|file| file.kind.starts_with("text/css")));
    }

    #[test]
    fn an_address_with_other_parameters() {
        let mut environment = Environment::new();
        environment.add_function("address", address);
        environment.set_auto_escape_callback(|_| minijinja::AutoEscape::Html);
        let shown = |template: &str| {
            environment.render_str(template, json!({"path": "/gear/bags.html", "query": {"color": "49,50", "p": "3", "q": "a b"}})).unwrap()
        };
        assert_eq!(
            shown(r#"{{ address("p", 2) }}"#),
            "/gear/bags.html?color=49,50&amp;p=2&amp;q=a%20b"
        );
        assert_eq!(
            shown(r#"{{ address("color", none, "q", none) }}"#),
            "/gear/bags.html"
        );
        assert_eq!(
            shown(r#"{{ address("size", 12, "p", none) }}"#),
            "/gear/bags.html?color=49,50&amp;q=a%20b&amp;size=12"
        );
    }

    #[test]
    fn a_theme_of_your_own_comes_first() {
        let theme = std::env::temp_dir().join(format!("rustgento-theme-{}", std::process::id()));
        std::fs::create_dir_all(theme.join("templates/parts")).unwrap();
        std::fs::create_dir_all(theme.join("static")).unwrap();
        std::fs::write(theme.join("templates/parts/logo.html"), "<b>My shop</b>").unwrap();
        std::fs::write(theme.join("static/shop.css"), "body{}").unwrap();
        let view = View::new(Some(&theme)).unwrap();
        std::fs::remove_dir_all(&theme).unwrap();
        assert_eq!(
            view.render("parts/logo.html", &json!({})).unwrap(),
            "<b>My shop</b>"
        );
        assert_eq!(view.file("shop.css").unwrap().body, b"body{}");
        assert!(view.file("shop.js").is_some());
    }
}
