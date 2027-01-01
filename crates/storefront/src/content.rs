use futures::future::BoxFuture;
use magento::{Fields, Magento, Result, Store};
use regex::{Captures, Regex};
use std::collections::HashMap;
use std::sync::LazyLock;

static DIRECTIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\{\{(\w+)(.*?)\}\}").unwrap());
static VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)(\w+)=(?:"(.*?)"|'(.*?)')"#).unwrap());

/// Texts of the admin, with Magento's directives in them: `{{store url="about-us"}}`, `{{media url="..."}}` and
/// `{{block id="..."}}`. The others, such as widgets, are PHP classes of Magento and leave nothing.
pub struct Content<'a>(pub &'a Magento);

impl Content<'_> {
    pub fn render<'b>(
        &'b self,
        text: &'b str,
        store: &'b Store,
        depth: usize,
    ) -> BoxFuture<'b, Result<String>> {
        Box::pin(async move {
            let found: Vec<(String, HashMap<String, String>)> = DIRECTIVE
                .captures_iter(text)
                .map(|one| (one[1].to_string(), values(&one[2])))
                .collect();
            if found.is_empty() {
                return Ok(text.to_string());
            }
            let block_of = |values: &HashMap<String, String>| {
                values.get("id").or(values.get("block_id")).cloned()
            };
            let names: Vec<String> = found
                .iter()
                .filter(|(name, _)| name == "block")
                .filter_map(|(_, values)| block_of(values))
                .collect();
            let mut blocks = HashMap::new();
            if depth > 0 && !names.is_empty() {
                for (name, block) in self.0.cms().blocks(&names, store).await? {
                    blocks.insert(
                        name,
                        self.render(block.text("content"), store, depth - 1).await?,
                    );
                }
            }
            let media = self.0.images().base_url(store).await?;
            let mut all = found.iter();
            Ok(DIRECTIVE
                .replace_all(text, |_: &Captures| {
                    let Some((name, values)) = all.next() else {
                        return String::new();
                    };
                    let value = |key: &str| values.get(key).map(String::as_str).unwrap_or("");
                    match name.as_str() {
                        "store" => {
                            let path = if value("url").is_empty() {
                                value("direct_url")
                            } else {
                                value("url")
                            };
                            html_escape::encode_double_quoted_attribute(&format!(
                                "/{}",
                                path.trim_start_matches('/')
                            ))
                            .into_owned()
                        }
                        "media" => html_escape::encode_double_quoted_attribute(&format!(
                            "{media}{}",
                            value("url")
                        ))
                        .into_owned(),
                        "block" => block_of(values)
                            .and_then(|name| blocks.get(&name).cloned())
                            .unwrap_or_default(),
                        _ => String::new(),
                    }
                })
                .into_owned())
        })
    }
}

fn values(text: &str) -> HashMap<String, String> {
    VALUE
        .captures_iter(text)
        .map(|one| {
            let value = one.get(2).or(one.get(3)).map_or("", |value| value.as_str());
            (
                one[1].to_string(),
                html_escape::decode_html_entities(value).into_owned(),
            )
        })
        .collect()
}

/// A text without its tags, for a description of a page.
pub fn without_tags(html: &str) -> String {
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").unwrap());
    let text = TAG.replace_all(html, " ");
    html_escape::decode_html_entities(&text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_values_of_a_directive_are_read() {
        let found = values(r#" url="about-us" id='footer &amp; more' other=plain"#);
        assert_eq!(found["url"], "about-us");
        assert_eq!(found["id"], "footer & more");
        assert!(!found.contains_key("other"));
    }

    #[test]
    fn a_text_without_its_tags() {
        assert_eq!(
            without_tags("<p>A  bag<br>for &amp; you</p>"),
            "A bag for & you"
        );
    }
}
