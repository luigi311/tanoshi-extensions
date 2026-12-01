use crate::{
    NAME, NHentai, URL,
    cache::{CdnKind, CdnLookup},
    parse::{
        Gallery, build_gallery_page_urls, gallery_api_url, parse_cdn_server, parse_gallery,
        parse_manga_list,
    },
};
use anyhow::{Context, Result};
use networking::parse_browser_json;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::time::Instant;
use tanoshi_lib::prelude::MangaInfo;
use url::Url;

#[derive(Deserialize)]
pub(super) struct GalleryMetadataResponse {
    pub(super) id: u64,
    pub(super) title: GalleryTitle,
    pub(super) cover: Option<GalleryCover>,
    pub(super) num_pages: Option<u32>,
    pub(super) upload_date: Option<i64>,
    #[serde(default)]
    pub(super) tags: Vec<GalleryTag>,
}

#[derive(Deserialize)]
pub(super) struct GalleryTitle {
    pub(super) pretty: Option<String>,
    pub(super) english: Option<String>,
    pub(super) japanese: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct GalleryCover {
    pub(super) path: String,
}

#[derive(Deserialize)]
pub(super) struct GalleryTag {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) name: String,
}

#[derive(Deserialize)]
pub(super) struct GalleryListResponse {
    pub(super) result: Vec<Value>,
}

#[derive(Deserialize)]
pub(super) struct GalleryListItem {
    pub(super) id: u64,
    pub(super) english_title: String,
    pub(super) japanese_title: Option<String>,
    pub(super) thumbnail: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GalleryApiResponse {
    pub(super) id: u64,
    pub(super) media_id: String,
    pub(super) pages: Vec<GalleryApiPage>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GalleryApiPage {
    pub(super) number: u32,
    pub(super) path: String,
}

#[derive(Deserialize)]
struct CdnConfigResponse {
    #[serde(default)]
    image_servers: Vec<String>,
    #[serde(default)]
    thumb_servers: Vec<String>,
}

impl NHentai {
    fn fetch_json<T: DeserializeOwned>(&self, url: &str, resource: &str) -> Result<T> {
        let body = self
            .client
            .fetch_text(url)
            .with_context(|| format!("{resource} request failed: {url}"))?;
        parse_browser_json(&body, resource)
            .with_context(|| format!("{resource} response from {url}"))
    }

    pub(super) fn fetch_gallery(&self, path: &str) -> Result<Gallery> {
        let (id, url) = gallery_api_url(path)?;
        {
            let mut cache = self
                .gallery_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(gallery) = cache.get(&url, Instant::now()) {
                log::debug!("{NAME}: gallery cache hit url={url}");
                return Ok(gallery);
            }
        }

        let gallery = parse_gallery(self.fetch_json(&url, "NHentai gallery API")?, id)?;
        let mut cache = self
            .gallery_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(url, gallery.clone(), Instant::now());
        Ok(gallery)
    }

    fn fetch_cdn_server(&self, kind: CdnKind) -> Result<Option<Url>> {
        {
            let mut cache = self
                .cdn_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match cache.get(kind, Instant::now()) {
                CdnLookup::Ready(server) => {
                    log::debug!("{NAME}: CDN config cache hit");
                    return Ok(Some(server));
                }
                CdnLookup::ThumbnailUnavailable => return Ok(None),
                CdnLookup::Unfetched => {}
            }
        }

        let cdn_url = format!("{URL}/api/v2/cdn");
        let cdn: CdnConfigResponse =
            self.fetch_json(&cdn_url, "NHentai CDN API")
                .inspect_err(|_| {
                    if matches!(kind, CdnKind::Thumbnail) {
                        self.cdn_cache
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .defer_thumbnail_retry(Instant::now());
                    }
                })?;
        let image_server = parse_cdn_server(&cdn.image_servers).context("image CDN");
        let thumb_server = parse_cdn_server(&cdn.thumb_servers).context("thumbnail CDN");

        let mut cache = self
            .cdn_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(
            image_server.as_ref().ok().cloned(),
            thumb_server.as_ref().ok().cloned(),
            Instant::now(),
        );
        match kind {
            CdnKind::Image => image_server,
            CdnKind::Thumbnail => thumb_server,
        }
        .map(Some)
        .with_context(|| format!("NHentai CDN response from {cdn_url}"))
    }

    fn fetch_thumb_server(&self) -> Option<Url> {
        match self.fetch_cdn_server(CdnKind::Thumbnail) {
            Ok(server) => server,
            Err(error) => {
                log::warn!("Unable to load NHentai thumbnails: {error:#}");
                None
            }
        }
    }

    pub(super) fn fetch_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let gallery = self.fetch_gallery(&path)?;
        let thumb_server = gallery
            .cover_path
            .as_ref()
            .and_then(|_| self.fetch_thumb_server());
        Ok(gallery.into_manga(path, thumb_server.as_ref()))
    }

    pub(super) fn get_manga_list(&self, url: &str) -> Result<Vec<MangaInfo>> {
        let response: GalleryListResponse = self.fetch_json(url, "NHentai listing API")?;
        if response.result.is_empty() {
            return Ok(Vec::new());
        }
        let thumb_server = self.fetch_thumb_server();
        parse_manga_list(response, url, thumb_server.as_ref())
    }

    pub(super) fn fetch_pages(&self, path: String) -> Result<Vec<String>> {
        log::debug!("{NAME}: get_pages path={path}");
        let (id, url) = gallery_api_url(&path)?;
        let gallery = self.fetch_json(&url, "NHentai gallery API")?;
        let image_server = self
            .fetch_cdn_server(CdnKind::Image)?
            .context("NHentai image CDN is unavailable")?;
        build_gallery_page_urls(id, &gallery, &image_server)
    }
}
