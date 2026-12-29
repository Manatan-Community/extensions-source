use novel_pages::*;
use std::io::{Cursor, Read};

const BASE: &str = "https://bunkobon.moe";
#[derive(Clone, Copy)]
pub enum Source {
    English,
    Japanese,
}
#[cfg(target_arch = "wasm32")]
manatan_sdk::export_extension!(manatan_sdk::Extension::new()
    .novel("bunkobon", Source::English)
    .novel("bunkobon-ja", Source::Japanese));

impl Source {
    // Site routes use jp, while the reader uses ISO ja.
    fn route(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Japanese => "jp",
        }
    }
    fn language(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Japanese => "ja",
        }
    }
    fn series_id(self, key: &str) -> Result<u64> {
        let ids = parts(BASE, key, "series")?;
        if ids.len() != 2 || ids[1] != self.route() {
            return Err(Error::new("Unexpected series language"));
        }
        ids[0].parse().map_err(|_| Error::new("Invalid series ID"))
    }
    fn title(self, v: &Value) -> Result<&str> {
        let (primary, fallback) = match self {
            Self::Japanese => ("title_orig", "title"),
            Self::English => ("title", "title_orig"),
        };
        field(v, primary).or_else(|_| field(v, fallback))
    }
    fn series(self, v: &Value, id: u64) -> Result<CatalogItem> {
        let mut i = item(
            &format!("{BASE}/series/{id}/{}", self.route()),
            self.title(v)?,
            Some(format!("{BASE}/data/official/covers/{id}.webp")),
        );
        i.language = Some(self.language().into());
        i.description = v["book_description"]["description"]
            .as_str()
            .or_else(|| v["description"].as_str())
            .map(String::from);
        i.tags = v["genres"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(String::from))
            .collect();
        Ok(i)
    }
    fn list(self, n: u32, sort: &str, q: &str) -> Result<Paged<CatalogItem>> {
        let offset = u64::from(n.saturating_sub(1)) * 20;
        let mut link = url(BASE, "/api/catalog")?;
        link.query_pairs_mut()
            .append_pair("cat", self.route())
            .append_pair("sort", sort)
            .append_pair("q", q.trim())
            .append_pair("limit", "20")
            .append_pair("offset", &offset.to_string());
        let data = api(BASE, link.as_str())?;
        let rows = data["items"]
            .as_array()
            .ok_or_else(|| Error::new("Missing catalog"))?;
        let mut result = vec![];
        for row in rows {
            if let Some(id) = row["ranobedbId"].as_u64() {
                result.push(self.series(row, id)?)
            }
        }
        Ok(Paged::new(
            result,
            offset + (rows.len() as u64) < data["total"].as_u64().unwrap_or(0),
        ))
    }
    fn detail(self, id: u64) -> Result<Value> {
        api(BASE, &format!("/api/series?id={id}&lang={}", self.route()))
    }
    fn volumes(self, data: &Value) -> Result<Vec<NovelChapter>> {
        let books = data["books"]
            .as_array()
            .ok_or_else(|| Error::new("No books found"))?;
        let mut out = vec![];
        for book in books {
            // The series endpoint already selects the edition. The row language
            // describes its metadata, even for Japanese books with English titles.
            if book["locked"] == true || book["hidden"] == true {
                continue;
            }
            let Some(id) = book["id"].as_u64() else {
                continue;
            };
            let num = book["sort_order"].as_f64().map(|x| x as f32);
            let mut entry = chapter(
                format!("{BASE}/book/{id}/{}", self.route()),
                self.title(book)?.into(),
                None,
            );
            entry.language = Some(self.language().into());
            entry.volume_number = num;
            out.push(entry);
        }
        out.sort_by(|a, b| {
            b.volume_number
                .partial_cmp(&a.volume_number)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(out)
    }
}
// Read only the package and linear spine. Never extract files to disk or
// follow links to external resources from a book.
fn epub(bytes: &[u8]) -> Result<String> {
    let invalid = || Error::new("Invalid or unsupported EPUB volume");
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| invalid())?;
    let mut remaining = 12 * 1024 * 1024u64;
    let mut read = |name: &str| -> Result<String> {
        let mut file = zip.by_name(name).map_err(|_| invalid())?;
        let mut data = String::new();
        let cap = remaining.min(3 * 1024 * 1024);
        if file.size() > cap {
            return Err(invalid());
        }
        let size = file
            .by_ref()
            .take(cap + 1)
            .read_to_string(&mut data)
            .map_err(|_| invalid())? as u64;
        if size > cap {
            return Err(invalid());
        }
        remaining -= size;
        Ok(data)
    };
    let container = read("META-INF/container.xml")?;
    let xml = roxmltree::Document::parse(&container).map_err(|_| invalid())?;
    let opf = xml
        .descendants()
        .find(|n| n.has_tag_name("rootfile"))
        .and_then(|n| n.attribute("full-path"))
        .ok_or_else(invalid)?;
    let package = read(opf)?;
    let doc = roxmltree::Document::parse(&package).map_err(|_| invalid())?;
    let base = url(BASE, opf)?;
    let pages = doc
        .descendants()
        .filter(|n| {
            n.has_tag_name("item") && n.attribute("media-type") == Some("application/xhtml+xml")
        })
        .filter_map(|n| Some((n.attribute("id")?, n.attribute("href")?)))
        .collect::<std::collections::HashMap<_, _>>();
    let mut result = String::new();
    let blocks = selector(concat!(
        "body p,body h1,body h2,body h3,body h4,",
        "body li:not(:has(p)),body pre,body blockquote:not(:has(p))"
    ))?;
    for part in doc
        .descendants()
        .filter(|n| n.has_tag_name("itemref") && n.attribute("linear") != Some("no"))
    {
        let Some(path) = part.attribute("idref").and_then(|id| pages.get(id)) else {
            continue;
        };
        let u = url(base.as_str(), path)?;
        let raw = read(u.path().trim_start_matches('/'))?;
        let normalized = expand_empty_scripts(&raw);
        let page = html::document(&normalized);
        for node in page.select(&blocks) {
            let line = normalize_space(&html::text(node));
            if line.is_empty() {
                continue;
            }
            let tag = match node.value().name() {
                "h1" | "h2" | "h3" | "h4" => "h2",
                _ => "p",
            };
            let safe = line
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            result.push_str(&format!("<{tag}>{safe}</{tag}>"));
            if result.len() > 5 * 1024 * 1024 {
                return Err(invalid());
            }
        }
    }
    if result.is_empty() {
        return Err(Error::new("This EPUB contains no readable text"));
    }
    Ok(result)
}
// XHTML permits empty script elements. HTML parsers otherwise consume the
// rest of the chapter as script data up to the next closing script tag.
fn expand_empty_scripts(raw: &str) -> std::borrow::Cow<'_, str> {
    let Some(body) = raw.find("<html") else {
        return raw.into();
    };
    let Ok(doc) = roxmltree::Document::parse(&raw[body..]) else {
        return raw.into();
    };
    let mut out = String::new();
    let mut start = 0;
    for node in doc.descendants().filter(|n| n.has_tag_name("script")) {
        let end = body + node.range().end;
        if raw[body..][node.range()].ends_with("/>") {
            out.push_str(&raw[start..end - 2]);
            out.push_str("></script>");
            start = end;
        }
    }
    if start == 0 {
        return raw.into();
    }
    out.push_str(&raw[start..]);
    out.into()
}

impl NovelSource for Source {
    fn popular(&mut self, n: u32) -> Result<Paged<CatalogItem>> {
        self.list(n, "popular", "")
    }
    fn latest(&mut self, n: u32) -> Result<Paged<CatalogItem>> {
        self.list(n, "newest", "")
    }
    fn search(&mut self, q: &str, n: u32, _: &Value) -> Result<Paged<CatalogItem>> {
        self.list(n, "popular", q)
    }
    fn details(&mut self, i: CatalogItem) -> Result<CatalogItem> {
        let id = self.series_id(&i.key)?;
        let mut result = self.series(&self.detail(id)?, id)?;
        result.initialized = true;
        Ok(result)
    }
    fn chapters(&mut self, i: CatalogItem) -> Result<Vec<NovelChapter>> {
        self.volumes(&self.detail(self.series_id(&i.key)?)?)
    }
    fn text(&mut self, i: CatalogItem, c: NovelChapter) -> Result<NovelText> {
        let id = self.series_id(&i.key)?;
        if !self
            .volumes(&self.detail(id)?)?
            .iter()
            .any(|v| v.key == c.key)
        {
            return Err(Error::new("Volume not available in this series"));
        }
        let book = parts(BASE, &c.key, "book")?[0];
        let response = Client::browser()
            .get(format!(
                "{BASE}/api/reader-epub?id={book}&lang={}&download=1",
                self.route()
            ))
            .header(
                "Accept",
                "application/epub+zip,application/octet-stream,*/*",
            )
            .timeout_ms(55000)
            .max_body_bytes(64 * 1024 * 1024)
            .send()?
            .error_for_status()?;
        let body = epub(response.bytes())?;
        Ok(NovelText {
            title: c.title,
            base_url: Some(c.key),
            html: Some(body),
            ..Default::default()
        })
    }
    fn handle_url(&mut self, s: &str) -> Result<Option<UrlResolveResult>> {
        let Ok(id) = self.series_id(s) else {
            return Ok(None);
        };
        let mut result = resolve(format!("{BASE}/series/{id}/{}", self.route()), None);
        if let Some(item) = &mut result.item {
            item.language = Some(self.language().into());
        }
        Ok(Some(result))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_language_routes() {
        for (source, route, other) in [
            (Source::English, "en", "jp"),
            (Source::Japanese, "jp", "en"),
        ] {
            assert_eq!(
                source
                    .series_id(&format!("{BASE}/series/1/{route}"))
                    .unwrap(),
                1
            );
            assert!(source
                .series_id(&format!("{BASE}/series/1/{other}"))
                .is_err());
            let books = serde_json::json!({"books":[
                {"lang":"en","title":"English","title_orig":"日本語","id":2,"sort_order":31},
                {"lang":"ja","title":"Second","id":5,"sort_order":32},
                {"lang":"ja","title":"Locked","id":3,"locked":true},
                {"lang":"en","title":"Hidden","id":4,"hidden":true}
            ]});
            let rows = source.volumes(&books).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1].key, format!("{BASE}/book/2/{route}"));
            assert_eq!(rows[1].volume_number, Some(31.0));
            assert_eq!(rows[1].chapter_number, None);
            assert_eq!(
                rows[1].title.as_deref(),
                Some(if route == "jp" {
                    "日本語"
                } else {
                    "English"
                })
            );
            let lang = if route == "jp" { "ja" } else { "en" };
            assert_eq!(rows[0].language.as_deref(), Some(lang));
            let series = source
                .series(&serde_json::json!({"title":"Series"}), 1)
                .unwrap();
            assert_eq!(series.language.as_deref(), Some(lang));
            let mut resolver = source;
            let resolved = resolver
                .handle_url(&series.key)
                .unwrap()
                .unwrap()
                .item
                .unwrap();
            assert_eq!(resolved.language, series.language);
            assert!(resolver
                .handle_url(&format!("{BASE}/series/1/{other}"))
                .unwrap()
                .is_none());
            assert_eq!(rows[0].key, format!("{BASE}/book/5/{route}"));
            assert_eq!(rows[0].title.as_deref(), Some("Second"));
        }
    }
    #[test]
    fn rejects_invalid_epub() {
        assert!(epub(b"not a volume").is_err());
    }

    #[test]
    fn follows_spine_and_escapes_text() {
        use std::io::Write;
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (path, body) in [
            (
                "META-INF/container.xml",
                r#"<container><rootfile full-path="O/book.opf"/></container>"#,
            ),
            (
                "O/book.opf",
                r#"<package><manifest><item id="a" href="a.xhtml" media-type="application/xhtml+xml"/><item id="b" href="b.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="b"/><itemref idref="a"/></spine></package>"#,
            ),
            ("O/a.xhtml", "<p>Second</p>"),
            (
                "O/b.xhtml",
                "<p>First &amp; foremost</p><script>ignore()</script>",
            ),
        ] {
            z.start_file(path, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(body.as_bytes()).unwrap();
        }
        assert_eq!(
            epub(&z.finish().unwrap().into_inner()).unwrap(),
            "<p>First &amp; foremost</p><p>Second</p>"
        );
    }
}

#[cfg(test)]
mod xhtml_tests {
    #[test]
    fn empty_script_does_not_swallow_the_body() {
        let raw = r#"<!DOCTYPE html><html><head><script src="a.js"/></head><body><p>Reading</p></body></html>"#;
        let normalized = super::expand_empty_scripts(raw);
        assert!(normalized.contains("></script>"));
        assert!(normalized.contains("<p>Reading</p>"));
    }
}
