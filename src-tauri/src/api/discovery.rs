use serde::{Deserialize, Serialize};

use super::client::{describe_status_error, describe_transport_error, http_client};
use crate::error::{AppError, Result};

/// `GET /api/upload/token` — validates a token and reports what it may do.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenCheck {
    pub ok: bool,
    pub username: String,
    #[serde(default)]
    pub default_folder: Option<String>,
    #[serde(default)]
    pub images_enabled: bool,
    #[serde(default)]
    pub supported_video_types: Vec<String>,
    #[serde(default)]
    pub supported_image_types: Vec<String>,
}

/// `GET /api/upload/token/options` — the folders and games an upload may name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadOptions {
    #[serde(default)]
    pub default_folder: Option<String>,
    #[serde(default)]
    pub folders: FolderLists,
    #[serde(default)]
    pub games: Vec<Game>,
    /// Which folder each game's media belongs in, as Fireshare's scanner reads
    /// it. Absent on an instance that predates the field.
    #[serde(default)]
    pub folder_rules: FolderRules,
    /// The tags an upload may name. None from a Fireshare that predates the
    /// field, which is not the same as having no tags: the window says it
    /// cannot offer them rather than that there are none.
    #[serde(default)]
    pub tags: Option<Vec<Tag>>,
    /// The collections an upload may add a video to. None from a Fireshare
    /// that predates collections (before 1.10). Empty when the token's account
    /// may not add to them, as well as when there are none: Fireshare lists
    /// them only to an account allowed to manage collections.
    #[serde(default)]
    pub collections: Option<Vec<Collection>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Collection {
    /// Its id everywhere, links included. What an upload names it by.
    pub uuid: String,
    pub title: String,
    /// Who may open it: `public`, `private`, `password` or `users`. Anything
    /// but public makes an upload into it start private, so it stays out of
    /// the public feeds the collection is kept from.
    #[serde(default)]
    pub access: Option<String>,
}

impl UploadOptions {
    /// The collection with this uuid, when Fireshare offers it.
    pub fn collection(&self, uuid: &str) -> Option<&Collection> {
        self.collections.as_ref()?.iter().find(|c| c.uuid == uuid)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tag {
    pub id: i64,
    pub name: String,
    /// A hex colour, when the tag has one.
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FolderRules {
    #[serde(default)]
    pub video: Vec<FolderRule>,
    #[serde(default)]
    pub image: Vec<FolderRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderRule {
    pub folder: String,
    #[serde(default)]
    pub game_id: Option<i64>,
    #[serde(default)]
    pub game: Option<String>,
}

impl FolderRules {
    /// The folder Fireshare associates with this game, matched the way the
    /// server matches game names elsewhere: case-insensitively.
    pub fn folder_for(&self, game: &str, images: bool) -> Option<String> {
        let list = if images { &self.image } else { &self.video };
        list.iter()
            .find(|r| r.game.as_deref().is_some_and(|g| g.eq_ignore_ascii_case(game)))
            .map(|r| r.folder.clone())
    }
}

/// Video and image folders are listed separately because they are separate
/// directory trees on the server. A name valid for one is not necessarily valid
/// for the other, so the picker has to know which list it is offering.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FolderLists {
    #[serde(default)]
    pub video: Vec<String>,
    #[serde(default)]
    pub image: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Game {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub steamgriddb_id: Option<i64>,
}

fn host_of(base_url: &str) -> String {
    url::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| base_url.to_string())
}

async fn get_json<T: serde::de::DeserializeOwned>(
    base_url: &str,
    token: &str,
    path: &str,
) -> Result<T> {
    let client = http_client()?;
    let url = format!("{base_url}{path}");

    let response = client
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| describe_transport_error(&e, base_url))?;

    if !response.status().is_success() {
        return Err(describe_status_error(response, &host_of(base_url)).await);
    }

    // A reverse proxy or a captive portal will happily answer 200 with HTML.
    // Without this the failure surfaces as a serde message about expecting a
    // value, which tells the person nothing about what they got wrong.
    let body = response
        .text()
        .await
        .map_err(|e| describe_transport_error(&e, base_url))?;

    serde_json::from_str::<T>(&body).map_err(|_| {
        AppError::NotFireshare(format!(
            "{} answered, but not with Fireshare's API. Check that the address points at \
             Fireshare itself and not at a proxy or a login page in front of it.",
            host_of(base_url)
        ))
    })
}

pub async fn check_token(base_url: &str, token: &str) -> Result<TokenCheck> {
    get_json(base_url, token, "/api/upload/token").await
}

pub async fn fetch_options(base_url: &str, token: &str) -> Result<UploadOptions> {
    get_json(base_url, token, "/api/upload/token/options").await
}

/// The server also returns the existing item's title and url. Only presence is
/// used here — the picker says "in library", not which entry — so they are not
/// carried into the client's types until something needs them.
#[derive(Debug, Clone, Deserialize)]
pub struct ExistsAnswer {
    #[serde(default)]
    pub exists: bool,
    /// Where it already lives, when it does.
    #[serde(default)]
    pub url: Option<String>,
}

/// Whether the library already holds this file, asked before sending it.
///
/// Both media types need this and neither can do without it:
///
/// * A video is rejected on upload, but only once the file is on the server's
///   disk — for a chunked upload the whole thing has crossed the network before
///   the 409 comes back.
/// * An image is never rejected. The upload is accepted and the scan folds it
///   into the existing row, so without asking there is no way to find out at
///   all; the transfer is simply paid for and reported as a success.
///
/// An error here means "not known to be present", never "absent": a server too
/// old to have the route 404s, and the only safe reading of any failure is to
/// go ahead and upload.
pub async fn media_exists(
    base_url: &str,
    token: &str,
    id: &str,
    viewer: crate::api::identity::Viewer,
) -> Result<ExistsAnswer> {
    use crate::api::identity::Viewer;
    let param = match viewer {
        Viewer::Watch => "video_id",
        Viewer::Image => "image_id",
    };
    get_json(base_url, token, &format!("/api/upload/token/exists?{param}={id}")).await
}
