use crate::App;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::time::{sleep, Duration};

const TITLES_PER_LIST: usize = 50;
/// TMDB always sends 20 titles per page.
const PAGES: usize = TITLES_PER_LIST.div_ceil(20);
const REFRESH: Duration = Duration::from_secs(6 * 60 * 60);
const RETRY: Duration = Duration::from_secs(10 * 60);

#[derive(Deserialize, Serialize)]
pub struct TmdbConfig {
    token: String,
    #[serde(default = "default_url")]
    url: String,
    #[serde(default = "default_region")]
    region: String,
    #[serde(default = "default_language")]
    language: String,
}

fn default_url() -> String {
    "https://api.themoviedb.org/3".into()
}

fn default_region() -> String {
    "DE".into()
}

fn default_language() -> String {
    "de-DE".into()
}

#[derive(Serialize, Clone)]
pub struct HotLists {
    streaming: Vec<HotTitle>,
    cinema: Vec<HotTitle>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct HotTitle {
    title: String,
    year: Option<String>,
    rating: Option<f64>,
    description: Option<String>,
    /// Relative to the TMDB image server.
    poster: Option<String>,
}

#[derive(Deserialize)]
struct Page {
    results: Vec<Entry>,
}

/// Films and series use different names for the same fields.
#[derive(Deserialize)]
struct Entry {
    #[serde(alias = "name")]
    title: String,
    #[serde(alias = "first_air_date")]
    release_date: Option<String>,
    popularity: f64,
    vote_average: f64,
    vote_count: u32,
    overview: Option<String>,
    poster_path: Option<String>,
}

/// Keeps the lists in the app up to date.
pub async fn run(app: Arc<App>, config: TmdbConfig) {
    loop {
        let wait = match fetch(&config).await {
            Ok(lists) => {
                *app.hot.lock().unwrap() = Some(lists);
                REFRESH
            }
            Err(error) => {
                log::warn!("Could not load the hot list from TMDB: {}", error);
                RETRY
            }
        };
        sleep(wait).await;
    }
}

async fn fetch(config: &TmdbConfig) -> reqwest::Result<HotLists> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let get = async |path: &str, filter: &[(&str, &str)]| {
        let mut entries = Vec::new();
        for number in 1..=PAGES {
            let page: Page = client
                .get(format!("{}/{path}", config.url))
                .bearer_auth(&config.token)
                .query(&[("language", &config.language)])
                .query(&[("page", number)])
                .query(filter)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            entries.extend(page.results);
        }
        reqwest::Result::Ok(entries)
    };
    let on_subscription = [
        ("watch_region", config.region.as_str()),
        ("with_watch_monetization_types", "flatrate"),
        ("sort_by", "popularity.desc"),
    ];
    let mut streaming = get("discover/movie", &on_subscription).await?;
    streaming.extend(get("discover/tv", &on_subscription).await?);
    let cinema = get("movie/now_playing", &[("region", &config.region)]).await?;
    Ok(HotLists {
        streaming: most_popular(streaming),
        cinema: most_popular(cinema),
    })
}

fn most_popular(mut entries: Vec<Entry>) -> Vec<HotTitle> {
    entries.sort_by(|a, b| b.popularity.total_cmp(&a.popularity));
    entries
        .into_iter()
        .take(TITLES_PER_LIST)
        .map(|entry| HotTitle {
            title: entry.title,
            year: entry
                .release_date
                .and_then(|date| date.get(..4).map(str::to_string)),
            rating: Some(entry.vote_average).filter(|_| entry.vote_count > 0),
            description: entry.overview.filter(|text| !text.is_empty()),
            poster: entry.poster_path,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn films_and_series_are_merged_by_popularity() {
        let page: Page = serde_json::from_str(
            r#"{"results": [
                {"title": "Film", "release_date": "2026-11-02", "popularity": 5.5, "vote_average": 7.25, "vote_count": 10, "overview": "A plot.", "poster_path": "/film.jpg"},
                {"name": "Series", "first_air_date": "", "popularity": 90, "vote_average": 0, "vote_count": 0, "overview": "", "poster_path": null}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            most_popular(page.results),
            [
                HotTitle {
                    title: "Series".into(),
                    year: None,
                    rating: None,
                    description: None,
                    poster: None,
                },
                HotTitle {
                    title: "Film".into(),
                    year: Some("2026".into()),
                    rating: Some(7.25),
                    description: Some("A plot.".into()),
                    poster: Some("/film.jpg".into()),
                },
            ]
        );
    }
}
