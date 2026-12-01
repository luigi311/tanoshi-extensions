use crate::{
    ID, URL,
    api::{GalleryApiResponse, GalleryListItem, GalleryListResponse, GalleryMetadataResponse},
};
use anyhow::{Context, Result, anyhow, ensure};
use extension_utils::unique_text;
use tanoshi_lib::prelude::{ChapterInfo, MangaInfo};
use url::Url;

pub(super) fn parse_cdn_server(servers: &[String]) -> Result<Url> {
    // The first server is source policy: an invalid entry must not select a fallback.
    let server = servers
        .first()
        .context("NHentai CDN API returned no servers")?
        .trim();
    anyhow::ensure!(
        !server.contains('\\') && !server.chars().any(char::is_control),
        "NHentai CDN first server contains a backslash or control character"
    );
    let server =
        Url::parse(server).context("NHentai CDN first server is not a valid absolute URL")?;
    anyhow::ensure!(
        matches!(server.scheme(), "http" | "https") && server.host_str().is_some(),
        "NHentai CDN first server must use HTTP(S) with a host"
    );
    anyhow::ensure!(
        server.username().is_empty()
            && server.password().is_none()
            && server.query().is_none()
            && server.fragment().is_none(),
        "NHentai CDN first server must be a base URL without credentials, query or fragment"
    );
    Ok(server)
}

pub(super) fn gallery_api_url(path: &str) -> Result<(u64, String)> {
    extension_utils::source_request_url(URL, path)?;
    let id = path
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/')
        .strip_prefix("/g/")
        .filter(|id| id.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|id| *id > 0)
        .with_context(|| format!("invalid NHentai gallery path: {path}"))?;
    Ok((id, format!("{URL}/api/v2/galleries/{id}")))
}

fn validate_gallery_id(actual: u64, expected: u64) -> Result<()> {
    ensure!(
        actual == expected,
        "NHentai gallery API response id mismatch: expected {expected}, found {actual}"
    );
    Ok(())
}

fn asset_url(server: &Url, path: &str) -> String {
    format!(
        "{}/{}",
        server.as_str().trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

fn cover_url(server: Option<&Url>, path: Option<&str>) -> String {
    server
        .zip(path.map(str::trim).filter(|path| !path.is_empty()))
        .map(|(server, path)| asset_url(server, path))
        .unwrap_or_default()
}

/// Validated source metadata shared by manga detail and synthetic chapter mapping.
/// Stored identities are supplied by the caller rather than cached here.
#[derive(Clone)]
pub(super) struct Gallery {
    title: String,
    author: Vec<String>,
    genre: Vec<String>,
    description: Option<String>,
    pub(super) cover_path: Option<String>,
    scanlator: Option<String>,
    uploaded: i64,
}

impl Gallery {
    pub(super) fn into_manga(self, path: String, thumb_server: Option<&Url>) -> MangaInfo {
        MangaInfo {
            source_id: ID,
            title: self.title,
            author: self.author,
            genre: self.genre,
            description: self.description,
            cover_url: cover_url(thumb_server, self.cover_path.as_deref()),
            status: None,
            path,
        }
    }

    pub(super) fn into_chapter(self, path: String) -> ChapterInfo {
        ChapterInfo {
            source_id: ID,
            title: "Chapter 1".into(),
            path,
            number: 1.0,
            scanlator: self.scanlator,
            uploaded: self.uploaded,
        }
    }
}

pub(super) fn build_gallery_page_urls(
    gallery_id: u64,
    gallery: &GalleryApiResponse,
    image_server: &Url,
) -> Result<Vec<String>> {
    validate_gallery_id(gallery.id, gallery_id)?;
    if gallery.pages.is_empty() {
        return Err(anyhow!(
            "gallery {gallery_id} ({}) API response contains no pages",
            gallery.media_id
        ));
    }

    let mut pages = gallery.pages.iter().collect::<Vec<_>>();
    pages.sort_by_key(|page| page.number);
    for (index, page) in pages.iter().enumerate() {
        let expected = index + 1;
        anyhow::ensure!(
            u64::from(page.number) == expected as u64,
            "gallery {gallery_id} ({}) API response has invalid page sequence: expected page {expected}, found {}; pages must be consecutive starting at 1",
            gallery.media_id,
            page.number
        );
    }

    pages
        .iter()
        .map(|page| {
            if page.path.trim().is_empty() {
                return Err(anyhow!(
                    "gallery {gallery_id} API response contains an empty page path"
                ));
            }
            Ok(asset_url(image_server, &page.path))
        })
        .collect()
}

pub(super) fn parse_manga_list(
    response: GalleryListResponse,
    url: &str,
    thumb_server: Option<&Url>,
) -> Result<Vec<MangaInfo>> {
    let count = response.result.len();
    let mut manga_list = Vec::with_capacity(count);
    for (index, item) in response.result.into_iter().enumerate() {
        let manga = serde_json::from_value::<GalleryListItem>(item)
            .map_err(anyhow::Error::from)
            .and_then(|item| {
                ensure!(item.id > 0, "invalid gallery id {}", item.id);
                let title = first_title([
                    Some(item.english_title.as_str()),
                    item.japanese_title.as_deref(),
                ])
                .context("missing title")?;
                Ok(MangaInfo {
                    source_id: ID,
                    status: None,
                    title,
                    author: vec![],
                    genre: vec![],
                    description: None,
                    path: format!("/g/{}/", item.id),
                    cover_url: cover_url(thumb_server, item.thumbnail.as_deref()),
                })
            });
        match manga {
            Ok(manga) => manga_list.push(manga),
            Err(error) => log::warn!(
                "Skipping NHentai gallery {} from {url}: {error:#}",
                index + 1
            ),
        }
    }
    ensure!(
        count == 0 || !manga_list.is_empty(),
        "NHentai listing from {url}: no valid manga (all {count} records rejected)"
    );
    Ok(manga_list)
}

fn first_title<'a>(titles: impl IntoIterator<Item = Option<&'a str>>) -> Option<String> {
    titles
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|title| !title.is_empty())
        .map(str::to_owned)
}

pub(super) fn parse_gallery(
    response: GalleryMetadataResponse,
    expected_id: u64,
) -> Result<Gallery> {
    validate_gallery_id(response.id, expected_id)?;
    let title = first_title([
        response.title.pretty.as_deref(),
        response.title.english.as_deref(),
        response.title.japanese.as_deref(),
    ])
    .with_context(|| format!("NHentai gallery {expected_id}: missing title"))?;
    let tags = |kind| {
        response
            .tags
            .iter()
            .filter(move |tag| tag.kind == kind)
            .map(|tag| tag.name.trim())
            .filter(|name| !name.is_empty())
    };

    let mut description = format!("#{}", response.id);
    for (label, kind) in [
        ("Parodies", "parody"),
        ("Characters", "character"),
        ("Languages", "language"),
        ("Categories", "category"),
    ] {
        let names = tags(kind).collect::<Vec<_>>().join(",");
        if !names.is_empty() {
            description.push_str(&format!("\n{label}: {names}"));
        }
    }
    if let Some(pages) = response.num_pages {
        description.push_str(&format!("\nPages: {pages}"));
    }

    Ok(Gallery {
        title,
        author: unique_text(tags("artist").map(str::to_owned)),
        genre: tags("tag").map(str::to_owned).collect(),
        description: Some(description),
        cover_path: response.cover.map(|cover| cover.path),
        scanlator: tags("group").next().map(str::to_owned),
        uploaded: response.upload_date.unwrap_or(0),
    })
}
