use crate::parse::Gallery;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use url::Url;

const GALLERY_CACHE_CAPACITY: usize = 4;
const GALLERY_CACHE_TTL: Duration = Duration::from_secs(15);
const CDN_CONFIG_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const THUMBNAIL_RETRY_INTERVAL: Duration = Duration::from_secs(30);

struct CachedGallery {
    url: String,
    gallery: Gallery,
    fetched_at: Instant,
}

#[derive(Default)]
pub(super) struct GalleryCache {
    entries: VecDeque<CachedGallery>,
}

#[derive(Clone, Copy)]
pub(super) enum CdnKind {
    Image,
    Thumbnail,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CdnLookup {
    Unfetched,
    Ready(Url),
    ThumbnailUnavailable,
}

struct CachedCdnConfig {
    image_server: Option<Url>,
    thumb_server: Option<Url>,
    fetched_at: Instant,
}

#[derive(Default)]
pub(super) struct CdnConfigCache {
    entry: Option<CachedCdnConfig>,
    thumbnail_retry_at: Option<Instant>,
}

impl CdnConfigCache {
    pub(super) fn get(&mut self, kind: CdnKind, now: Instant) -> CdnLookup {
        if self.entry.as_ref().is_some_and(|entry| {
            now.saturating_duration_since(entry.fetched_at) > CDN_CONFIG_CACHE_TTL
        }) {
            self.entry = None;
        }

        let server = self.entry.as_ref().and_then(|entry| match kind {
            CdnKind::Image => entry.image_server.as_ref(),
            CdnKind::Thumbnail => entry.thumb_server.as_ref(),
        });
        if let Some(server) = server {
            CdnLookup::Ready(server.clone())
        } else if matches!(kind, CdnKind::Thumbnail)
            && self
                .thumbnail_retry_at
                .is_some_and(|retry_at| now < retry_at)
        {
            CdnLookup::ThumbnailUnavailable
        } else {
            CdnLookup::Unfetched
        }
    }

    pub(super) fn defer_thumbnail_retry(&mut self, now: Instant) {
        self.thumbnail_retry_at = Some(now + THUMBNAIL_RETRY_INTERVAL);
    }

    pub(super) fn insert(
        &mut self,
        image_server: Option<Url>,
        thumb_server: Option<Url>,
        now: Instant,
    ) {
        self.thumbnail_retry_at = thumb_server
            .is_none()
            .then(|| now + THUMBNAIL_RETRY_INTERVAL);
        self.entry = Some(CachedCdnConfig {
            image_server,
            thumb_server,
            fetched_at: now,
        });
    }
}

impl GalleryCache {
    pub(super) fn get(&mut self, url: &str, now: Instant) -> Option<Gallery> {
        let index = self.entries.iter().position(|entry| entry.url == url)?;
        if now.saturating_duration_since(self.entries[index].fetched_at) > GALLERY_CACHE_TTL {
            self.entries.remove(index);
            return None;
        }

        let entry = self.entries.remove(index)?;
        let gallery = entry.gallery.clone();
        self.entries.push_front(entry);
        Some(gallery)
    }

    pub(super) fn insert(&mut self, url: String, gallery: Gallery, now: Instant) {
        self.entries.retain(|entry| entry.url != url);
        self.entries.push_front(CachedGallery {
            url,
            gallery,
            fetched_at: now,
        });
        self.entries.truncate(GALLERY_CACHE_CAPACITY);
    }
}
