use super::api::{GalleryApiPage, GalleryApiResponse, GalleryListResponse};
use super::cache::{CdnKind, CdnLookup};
use super::parse::{build_gallery_page_urls, gallery_api_url, parse_gallery, parse_manga_list};
use super::query::{PARODIES_FILTER, SORT_FILTER, TAG_FILTER};
use super::*;
use networking::parse_browser_json;
use serde_json::{from_value, json};
use std::time::{Duration, Instant};
use tanoshi_lib::prelude::InputType;

fn create_test_instance() -> NHentai {
    let preferences: Vec<Input> = vec![
        Input::Text {
            name: "Blacklist Tag".to_string(),
            state: Some("posession".to_string()),
        },
        Input::Select {
            name: "Language".to_string(),
            values: vec![
                InputType::String("Any".to_string()),
                InputType::String("English".to_string()),
                InputType::String("Japanese".to_string()),
                InputType::String("Chinese".to_string()),
            ],
            state: Some(1),
        },
    ];

    let mut nhentai: NHentai = NHentai::default();

    nhentai.set_preferences(preferences).unwrap();

    nhentai
}

#[test]
fn search_combines_text_filters_and_preferences() {
    let source = create_test_instance();
    let text = "A&B + 日本語";
    let text_filter = |name: &str, state: &str| Input::Text {
        name: name.into(),
        state: Some(state.into()),
    };
    let query_value = |url: &str| {
        let value = url
            .split('?')
            .nth(1)
            .unwrap()
            .split('&')
            .find_map(|part| part.strip_prefix("query="))
            .unwrap();
        urlencoding::decode(value).unwrap().into_owned()
    };
    let plain = source.search_url(1, Some(text.into()), None).unwrap();
    assert!(plain.starts_with("https://nhentai.net/api/v2/search?"));
    assert!(query_value(&plain).contains(text));
    assert!(query_value(&plain).contains("language:english"));
    assert!(query_value(&plain).contains("-tag:posession"));
    assert!(plain.contains("sort=popular&"));
    assert_eq!(
        plain,
        source
            .search_url(1, Some(text.into()), Some(vec![]))
            .unwrap()
    );
    let filters = vec![
        text_filter("Tag", "romance, -big breasts, , -"),
        text_filter("Future Field", "ignored"),
        Input::Select {
            name: "Sort".into(),
            values: vec![InputType::String("Popular Week".into())],
            state: Some(0),
        },
    ];
    for query in [None, Some(" ".into()), Some(text.into())] {
        let combined = source
            .search_url(2, query.clone(), Some(filters.clone()))
            .unwrap();
        let decoded = query_value(&combined);
        assert_eq!(decoded.contains(text), query.as_deref() == Some(text));
        for term in [
            "language:english",
            "-tag:posession",
            "tag:romance",
            r#"-tag:"big breasts""#,
        ] {
            assert!(decoded.contains(term), "missing {term}: {decoded}");
        }
        assert!(!decoded.contains("ignored"));
        assert!(!decoded.split_whitespace().any(|term| term == "-tag:"));
        assert!(combined.ends_with("sort=popular-week&page=2"));
    }
    for state in [-1, 4] {
        let filters = vec![Input::Select {
            name: "Sort".into(),
            values: vec![InputType::String("Popular".into())],
            state: Some(state),
        }];
        assert!(
            source
                .search_url(1, Some(text.into()), Some(filters))
                .unwrap_err()
                .to_string()
                .contains("Sort")
        );
    }
    let recent = Input::Select {
        name: "Sort".into(),
        values: vec![InputType::String("Recent".into())],
        state: Some(0),
    };
    assert!(
        source
            .search_url(1, None, Some(vec![recent]))
            .unwrap()
            .ends_with("sort=date&page=1")
    );
    for filters in [None, Some(vec![])] {
        assert!(source.search_url(1, None, filters.clone()).is_err());
        assert!(source.search_url(1, Some(" ".into()), filters).is_err());
    }
}

#[test]
fn unfiltered_browsing_uses_supported_api_queries() {
    let source = NHentai::default();
    let mut request = source.query_parts(None, None).unwrap();
    assert_eq!(
        request.url(2),
        "https://nhentai.net/api/v2/galleries?page=2"
    );
    request.sort = Some("popular");
    assert_eq!(
        request.url(2),
        "https://nhentai.net/api/v2/search?query=%22%22&sort=popular&page=2"
    );
}

#[test]
fn gallery_cache_keeps_validated_metadata_with_existing_expiry_and_lru_policy() {
    let now = Instant::now();
    let gallery = |id: u64, title: &str| {
        let response = from_value(json!({
            "id": id,
            "title": { "pretty": title },
            "cover": { "path": format!("galleries/{id}/cover.jpg") },
            "upload_date": 1_521_545_085,
        }))
        .unwrap();
        parse_gallery(response, id).unwrap()
    };
    let mut cache = GalleryCache::default();
    for id in 1..=4 {
        cache.insert(format!("gallery-{id}"), gallery(id, "Title"), now);
    }
    let cached = cache
        .get("gallery-1", now + Duration::from_secs(10))
        .unwrap();
    let thumb_server = url::Url::parse("https://thumbs.example/").unwrap();
    let detail = cached
        .clone()
        .into_manga("/g/1/".into(), Some(&thumb_server));
    let chapter = cached.into_chapter("/g/1".into());
    assert_eq!(detail.path, "/g/1/");
    assert_eq!(chapter.path, "/g/1");
    assert_eq!(
        detail.cover_url,
        "https://thumbs.example/galleries/1/cover.jpg"
    );
    assert_eq!(chapter.number, 1.0);
    assert_eq!(chapter.uploaded, 1_521_545_085);
    cache.insert(
        "gallery-5".into(),
        gallery(5, "Fifth"),
        now + Duration::from_secs(10),
    );
    assert!(
        cache
            .get("gallery-2", now + Duration::from_secs(10))
            .is_none()
    );
    // Access promotes an entry without extending its original TTL.
    assert!(
        cache
            .get("gallery-1", now + Duration::from_secs(15))
            .is_some()
    );
    assert!(
        cache
            .get(
                "gallery-1",
                now + Duration::from_secs(15) + Duration::from_nanos(1)
            )
            .is_none()
    );
    cache.insert(
        "gallery-5".into(),
        gallery(5, "Replacement"),
        now + Duration::from_secs(20),
    );
    assert_eq!(
        cache
            .get("gallery-5", now + Duration::from_secs(30))
            .unwrap()
            .into_manga("/g/5".into(), None)
            .title,
        "Replacement"
    );
    assert!(
        cache
            .get("gallery-5", now + Duration::from_secs(36))
            .is_none()
    );

    let mut cdn = CdnConfigCache::default();
    let image_server = url::Url::parse("https://cdn.example/").unwrap();
    cdn.insert(Some(image_server.clone()), Some(thumb_server.clone()), now);
    let expiry = now + Duration::from_secs(6 * 60 * 60);
    assert_eq!(
        cdn.get(CdnKind::Image, expiry),
        CdnLookup::Ready(image_server)
    );
    assert_eq!(
        cdn.get(CdnKind::Thumbnail, expiry),
        CdnLookup::Ready(thumb_server)
    );
    assert_eq!(
        cdn.get(CdnKind::Image, expiry + Duration::from_nanos(1)),
        CdnLookup::Unfetched
    );
}

#[test]
fn unavailable_thumbnail_server_retries_after_thirty_seconds() {
    let now = Instant::now();
    let retry_at = now + Duration::from_secs(30);
    let image = url::Url::parse("https://images.example/").unwrap();
    let thumbnail = url::Url::parse("https://thumbs.example/").unwrap();
    let mut cache = CdnConfigCache::default();

    assert_eq!(cache.get(CdnKind::Thumbnail, now), CdnLookup::Unfetched);
    cache.insert(Some(image.clone()), None, now);
    assert_eq!(
        cache.get(CdnKind::Thumbnail, retry_at - Duration::from_nanos(1)),
        CdnLookup::ThumbnailUnavailable
    );
    assert_eq!(
        cache.get(CdnKind::Thumbnail, retry_at),
        CdnLookup::Unfetched
    );
    assert_eq!(
        cache.get(CdnKind::Image, retry_at),
        CdnLookup::Ready(image.clone())
    );

    cache.defer_thumbnail_retry(retry_at);
    assert_eq!(
        cache.get(CdnKind::Thumbnail, retry_at),
        CdnLookup::ThumbnailUnavailable
    );
    let recovered_at = retry_at + Duration::from_secs(30);
    assert_eq!(
        cache.get(CdnKind::Thumbnail, recovered_at),
        CdnLookup::Unfetched
    );
    cache.insert(Some(image), Some(thumbnail.clone()), recovered_at);
    assert_eq!(
        cache.get(CdnKind::Thumbnail, recovered_at),
        CdnLookup::Ready(thumbnail)
    );
}

#[test]
fn gallery_api_page_numbers_sort_cdn_urls() {
    let gallery = GalleryApiResponse {
        id: 456,
        media_id: "123".to_string(),
        pages: vec![
            GalleryApiPage {
                number: 2,
                path: "galleries/123/2.webp".to_string(),
            },
            GalleryApiPage {
                number: 1,
                path: "galleries/123/1.jpg".to_string(),
            },
        ],
    };

    assert_eq!(
        build_gallery_page_urls(
            456,
            &gallery,
            &url::Url::parse("https://i2.nhentai.net/").unwrap()
        )
        .unwrap(),
        vec![
            "https://i2.nhentai.net/galleries/123/1.jpg",
            "https://i2.nhentai.net/galleries/123/2.webp",
        ]
    );
}

#[test]
fn gallery_api_metadata_preserves_detail_and_chapter_fields() {
    let response = json!({
        "id": 12,
        "title": { "pretty": "Gallery title", "english": "Another title" },
        "num_pages": 2,
        "upload_date": 1_521_545_085,
        "tags": [
            { "type": "parody", "name": "First" },
            { "type": "parody", "name": "Second" },
            { "type": "character", "name": "Character" },
            { "type": "language", "name": "English" },
            { "type": "category", "name": "Manga" },
            { "type": "artist", "name": " Jane Doe " },
            { "type": "artist", "name": "Jane Doe" },
            { "type": "group", "name": "Group" },
            { "type": "tag", "name": "Tag" },
            { "type": "tag", "name": " " }
        ],
    });
    let gallery = parse_gallery(from_value(response.clone()).unwrap(), 12).unwrap();
    let detail = gallery.clone().into_manga("/g/12".into(), None);
    assert_eq!(detail.title, "Gallery title");
    assert_eq!(
        detail.description.as_deref(),
        Some(
            "#12\nParodies: First,Second\nCharacters: Character\nLanguages: English\nCategories: Manga\nPages: 2"
        )
    );
    assert_eq!(detail.author, ["Jane Doe"]);
    assert_eq!(detail.genre, ["Tag"]);
    let chapter = gallery.into_chapter("/g/12/?ref=listing".into());
    assert_eq!(chapter.path, "/g/12/?ref=listing");
    assert_eq!(chapter.scanlator.as_deref(), Some("Group"));
    assert_eq!(chapter.uploaded, 1_521_545_085);

    assert!(parse_gallery(from_value(response).unwrap(), 13).is_err());
    let missing_title = from_value(json!({ "id": 12, "title": { "pretty": " " } })).unwrap();
    assert!(parse_gallery(missing_title, 12).is_err());

    for path in ["/g/12", "/g/12/", "/g/12/?ref=listing#top"] {
        assert_eq!(
            gallery_api_url(path).unwrap(),
            (12, "https://nhentai.net/api/v2/galleries/12".into())
        );
    }
    assert!(gallery_api_url("/other/../g/12").is_err());
}

#[test]
fn gallery_api_listing_maps_thumbnails_and_rejects_malformed_results() {
    let url = "https://nhentai.net/api/v2/search?query=test";
    let thumb_server = url::Url::parse("https://thumbs.example/").unwrap();
    let response = from_value(json!({
        "result": [
            { "id": 12, "english_title": " Title ", "thumbnail": "galleries/456/thumb.jpg" },
            { "id": "invalid", "english_title": "Invalid gallery" },
            { "id": 13, "english_title": " ", "japanese_title": "別のタイトル" }
        ],
        "num_pages": 1
    }))
    .unwrap();
    let result = parse_manga_list(response, url, Some(&thumb_server)).unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].title, "Title");
    assert_eq!(result[0].path, "/g/12/");
    assert_eq!(
        result[0].cover_url,
        "https://thumbs.example/galleries/456/thumb.jpg"
    );
    assert_eq!(result[1].title, "別のタイトル");
    assert!(result[1].cover_url.is_empty());

    let invalid = from_value(json!({ "result": [{ "id": 12 }] })).unwrap();
    assert!(parse_manga_list(invalid, url, None).is_err());
    let empty = from_value(json!({ "result": [], "num_pages": 0 })).unwrap();
    assert!(parse_manga_list(empty, url, None).unwrap().is_empty());
    assert!(from_value::<GalleryListResponse>(json!({ "error": "Rate limited" })).is_err());
}

#[test]
fn parse_flaresolverr_wrapped_api_response() {
    let response: GalleryApiResponse = parse_browser_json(
        r#"<html><body><pre>{"id":456,"media_id":"123","pages":[{"number":1,"path":"galleries/123/1.jpg"}]}</pre></body></html>"#,
        "NHentai gallery",
    )
    .unwrap();

    assert_eq!(response.media_id, "123");
    assert_eq!(response.pages[0].path, "galleries/123/1.jpg");
}

#[test]
#[ignore = "live source check"]
fn test_get_popular_manga() {
    let nhentai: NHentai = create_test_instance();

    let res = nhentai.get_popular_manga(1).unwrap();
    assert!(!res.is_empty());
}

#[test]
#[ignore = "live source check"]
fn test_get_latest_manga() {
    std::thread::sleep(std::time::Duration::from_secs(1));

    let nhentai: NHentai = create_test_instance();

    let res = nhentai.get_latest_manga(1).unwrap();
    assert!(!res.is_empty());
}

#[test]
#[ignore = "live source check"]
fn test_search_manga() {
    std::thread::sleep(std::time::Duration::from_secs(2));

    let nhentai: NHentai = create_test_instance();

    let res = nhentai
        .search_manga(1, Some("azur lane".to_string()), None)
        .unwrap();
    assert!(!res.is_empty());
}

#[test]
#[ignore = "live source check"]
fn test_search_manga_filter() {
    std::thread::sleep(std::time::Duration::from_secs(3));

    let nhentai: NHentai = create_test_instance();

    let mut filters = nhentai.filter_list();
    for filter in filters.iter_mut() {
        if SORT_FILTER.eq(filter)
            && let Input::Select { state, .. } = filter
        {
            *state = Some(1);
        } else if TAG_FILTER.eq(filter)
            && let Input::Text { state, .. } = filter
        {
            *state = Some("-big breasts".to_string());
        } else if PARODIES_FILTER.eq(filter)
            && let Input::Text { state, .. } = filter
        {
            *state = Some("azur-lane".to_string());
        }
    }
    let res = nhentai.search_manga(1, None, Some(filters)).unwrap();
    assert!(!res.is_empty());
}

#[test]
#[ignore = "live source check"]
fn test_get_manga_detail() {
    let nhentai: NHentai = create_test_instance();

    let res = nhentai.get_manga_detail("/g/385965".to_string()).unwrap();

    assert_eq!(res.title, "Lady, Maid ni datsu");
    assert!(res.genre.iter().all(|tag| !tag.trim().is_empty()));
    extension_utils::assert_valid_page_image(&nhentai, &res.cover_url);
}

#[test]
#[ignore = "live source check"]
fn test_get_chapters() {
    std::thread::sleep(std::time::Duration::from_secs(1));

    let nhentai: NHentai = create_test_instance();

    let res = nhentai.get_chapters("/g/385965".to_string()).unwrap();
    // A gallery is a complete work exposed as exactly one synthetic chapter.
    assert_eq!(res.len(), 1, "a gallery must contain exactly one chapter");
    assert_eq!(res[0].path, "/g/385965");
    assert_eq!(res[0].number, 1.0);
    assert!(res.iter().all(|chapter| chapter.uploaded > 0));
}

#[test]
#[ignore = "live source check"]
fn test_get_pages() {
    std::thread::sleep(std::time::Duration::from_secs(2));

    let nhentai: NHentai = create_test_instance();

    let page = "/g/385965".to_string();
    let res = nhentai.get_pages(page).unwrap();
    assert!(!res.is_empty());
    assert!(res[0].starts_with("https://i"));
    assert!(res[0].ends_with("/galleries/2099700/1.jpg"));
    extension_utils::assert_valid_page_image(&nhentai, &res[0]);

    let page = "/g/624576".to_string();
    let res = nhentai.get_pages(page).unwrap();
    assert!(!res.is_empty());
    assert!(res[1].starts_with("https://i"));
    assert!(res[1].ends_with("/galleries/3748415/2.webp"));
    extension_utils::assert_valid_page_image(&nhentai, &res[1]);
}
