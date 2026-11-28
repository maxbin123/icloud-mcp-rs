//! iCloud Contacts over CardDAV (RFC 6352).

pub mod vcard;

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;
use url::Url;

use crate::config::{CARDDAV_URL, Config};
use crate::dav::{DavClient, NS_CARDDAV, NS_CS, NS_DAV, Precondition, xml_escape};
use crate::error::{Error, Result};
use crate::util::digits_only;
use vcard::{Contact, NewContact};

const MULTIGET_CHUNK: usize = 200;

struct AddressBook {
    url: Url,
    ctag: Option<String>,
}

/// Cached contacts of one address book and the ctag they were fetched at.
type BookCache = HashMap<String, (Option<String>, Vec<Contact>)>;

pub struct CardDav {
    dav: DavClient,
    home: Mutex<Option<Url>>,
    /// Contacts per address book, keyed by URL, tagged with the ctag they were
    /// fetched at. A changed ctag means the book changed and is refetched.
    cache: Mutex<BookCache>,
}

impl CardDav {
    pub fn new(cfg: Arc<Config>) -> Self {
        Self {
            dav: DavClient::new(cfg.credentials.clone()),
            home: Mutex::new(None),
            cache: Mutex::new(HashMap::new()),
        }
    }

    async fn home(&self) -> Result<Url> {
        let mut home = self.home.lock().await;
        if let Some(h) = home.as_ref() {
            return Ok(h.clone());
        }
        let url = self
            .dav
            .discover_home(
                CARDDAV_URL,
                "/.well-known/carddav",
                NS_CARDDAV,
                "addressbook-home-set",
            )
            .await?;
        *home = Some(url.clone());
        Ok(url)
    }

    pub async fn check(&self) -> Result<String> {
        Ok(self.home().await?.to_string())
    }

    async fn address_books(&self) -> Result<Vec<AddressBook>> {
        let home = self.home().await?;
        let responses = self
            .dav
            .propfind(&home, "1", "<D:resourcetype/><D:displayname/><CS:getctag/>")
            .await?;
        Ok(responses
            .into_iter()
            .filter(|r| {
                r.prop(NS_DAV, "resourcetype")
                    .is_some_and(|p| p.has_descendant(NS_CARDDAV, "addressbook"))
            })
            .map(|r| AddressBook {
                ctag: r.text(NS_CS, "getctag"),
                url: r.href,
            })
            .collect())
    }

    async fn fetch_book(&self, book: &Url) -> Result<Vec<Contact>> {
        let listing = self
            .dav
            .propfind(book, "1", "<D:resourcetype/><D:getetag/>")
            .await?;
        let hrefs: Vec<String> = listing
            .iter()
            .filter(|r| r.href != *book && !r.href.path().ends_with('/'))
            .filter(|r| {
                !r.prop(NS_DAV, "resourcetype")
                    .is_some_and(|p| p.has_descendant(NS_DAV, "collection"))
            })
            .map(|r| r.href.path().to_string())
            .collect();

        let mut contacts = Vec::new();
        for chunk in hrefs.chunks(MULTIGET_CHUNK) {
            let body = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<CR:addressbook-multiget xmlns:D="DAV:" xmlns:CR="{NS_CARDDAV}">
<D:prop><D:getetag/><CR:address-data/></D:prop>
{}
</CR:addressbook-multiget>"#,
                chunk
                    .iter()
                    .map(|h| format!("<D:href>{}</D:href>", xml_escape(h)))
                    .collect::<String>()
            );
            for r in self.dav.report(book, "1", body).await? {
                if let Some(data) = r.prop(NS_CARDDAV, "address-data") {
                    if let Some(c) = vcard::parse_vcard(&data.text, r.href.as_str()) {
                        contacts.push(c);
                    }
                }
            }
        }
        Ok(contacts)
    }

    /// Every contact in every address book, sorted by display name.
    async fn all_contacts(&self) -> Result<Vec<Contact>> {
        let books = self.address_books().await?;
        let mut cache = self.cache.lock().await;
        let mut all = Vec::new();
        for book in &books {
            let key = book.url.to_string();
            let fresh = matches!(
                (cache.get(&key), &book.ctag),
                (Some((Some(cached), _)), Some(current)) if cached == current
            );
            if !fresh {
                let contacts = self.fetch_book(&book.url).await?;
                cache.insert(key.clone(), (book.ctag.clone(), contacts));
            }
            all.extend(cache[&key].1.iter().cloned());
        }
        cache.retain(|k, _| books.iter().any(|b| b.url.as_str() == k));
        all.sort_by_key(|c| c.display_name.to_lowercase());
        Ok(all)
    }

    pub async fn list(&self, count: usize, offset: usize) -> Result<(Vec<Contact>, usize)> {
        let all = self.all_contacts().await?;
        let total = all.len();
        Ok((all.into_iter().skip(offset).take(count).collect(), total))
    }

    pub async fn search(&self, query: &str, count: usize) -> Result<Vec<Contact>> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Err(Error::invalid("query must not be empty"));
        }
        let q_digits = digits_only(&q);
        // Treat the query as a phone number only if it is mostly digits.
        let phone_query = q_digits.len() >= 3
            && q.chars().all(|c| c.is_ascii_digit() || " +-().".contains(c));

        Ok(self
            .all_contacts()
            .await?
            .into_iter()
            .filter(|c| {
                let text_hit = [
                    Some(&c.display_name),
                    c.first_name.as_ref(),
                    c.last_name.as_ref(),
                    c.nickname.as_ref(),
                    c.organization.as_ref(),
                ]
                .into_iter()
                .flatten()
                .chain(c.emails.iter().map(|e| &e.value))
                .chain(c.phones.iter().map(|p| &p.value))
                .any(|s| s.to_lowercase().contains(&q));
                text_hit
                    || (phone_query
                        && c.phones.iter().any(|p| digits_only(&p.value).contains(&q_digits)))
            })
            .take(count)
            .collect())
    }

    pub async fn read(&self, handle: &str) -> Result<Contact> {
        let url = self.resolve_item(handle).await?;
        let (text, _) = self.dav.get(&url).await?;
        vcard::parse_vcard(&text, url.as_str())
            .ok_or_else(|| Error::NotFound(format!("{url} is a contact group, not a contact")))
    }

    pub async fn create(&self, new: &NewContact<'_>) -> Result<(String, String, String)> {
        let name = new.formatted_name().ok_or_else(|| {
            Error::invalid("Provide at least displayName, firstName/lastName or organization")
        })?;
        let books = self.address_books().await?;
        let book = books
            .first()
            .ok_or_else(|| Error::NotFound("no address book in this account".into()))?;
        let uid = uuid::Uuid::new_v4().to_string().to_uppercase();
        let card = vcard::build_vcard(&uid, new).expect("name checked above");
        let mut base = book.url.clone();
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let url = base
            .join(&format!("{uid}.vcf"))
            .map_err(|e| Error::Dav(e.to_string()))?;
        self.dav
            .put(&url, card, "text/vcard; charset=utf-8", Precondition::IfNoneMatchAny)
            .await?;
        self.cache.lock().await.clear();
        Ok((url.to_string(), uid, name))
    }

    pub async fn delete(&self, handle: &str) -> Result<String> {
        let url = self.resolve_item(handle).await?;
        self.dav.delete(&url).await?;
        self.cache.lock().await.clear();
        Ok(url.to_string())
    }

    /// Refuse collection URLs so a mix-up can't delete an address book.
    async fn resolve_item(&self, handle: &str) -> Result<Url> {
        let handle = handle.trim();
        let url = if handle.starts_with("https://") || handle.starts_with("http://") {
            Url::parse(handle).map_err(|e| Error::invalid(format!("Invalid contact URL: {e}")))?
        } else {
            self.home()
                .await?
                .join(handle)
                .map_err(|e| Error::invalid(format!("Invalid contact URL: {e}")))?
        };
        DavClient::check_url(&url)?;
        if url.path().ends_with('/') {
            return Err(Error::invalid(
                "That URL is an address book, not a contact. Pass the contact's url from \
                 list-contacts or search-contacts.",
            ));
        }
        Ok(url)
    }
}
