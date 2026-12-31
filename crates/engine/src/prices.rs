//! The prices a daemon has for the models its runs use, and how they stay fresh.
//!
//! A run is priced while it goes on, so nothing that prices waits for the network:
//! [`PriceFeed::cost`] reads the list in memory. That is the last one a daemon downloaded, which
//! stays in a file for the next daemon, or the copy built into Yunta (`cargo xtask prices` writes
//! it) when there is none or the copy is newer.
//!
//! [`PriceFeed::keep_fresh`] asks for the list when the daemon starts and once a day, and early
//! when a run uses a model the list lacks, because a model comes out before a day ends. A list
//! that did not arrive, or that is not whole, never takes the one before away: it leaves why, for
//! a screen that says how old the prices are. No run learns of it.
//!
//! LiteLLM changes its list several times a day, so most questions bring all of it. It comes
//! compressed, which makes it twenty times smaller.
//!
//! The feed asks through a [`ListClient`], so a test answers in the place of the network.
//!
//! What a run uses is priced by `Pricing`: the rates of the person who configures the machine,
//! over the published ones of the feed.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use reqwest::header::{HeaderValue, ACCEPT_ENCODING, CONTENT_ENCODING, ETAG, IF_NONE_MATCH};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use url::Url;
use yunta_domain::config::{PriceSource, PricesConfig};
use yunta_domain::id::{Digest, IdError, Timestamp};
use yunta_domain::prices::{self, Price, PriceList, PriceListCopy, Speed, UnreadableList};
use yunta_domain::spend::{Cost, CostSource, Rate, Usd};
use yunta_protocol::methods::Refresh;

use crate::cli_answers::is_within;
use crate::engine::Clock;
use crate::trust::{http_client_builder, DaemonCaBundle};

/// The file, under the data directory.
const FILE: &str = "prices.json";

/// The list a Yunta that never had a network prices with.
const BUILT_IN: &str = include_str!("../data/prices.json");

/// A day: a provider announces a new price days before it holds.
const FRESH_FOR_MS: i64 = 24 * 60 * 60 * 1_000;

/// An hour: a computer that was asleep or had no network when the list was due gets it soon after
/// it is back, and a server that is down is not asked all the time.
const LOOKS_EVERY: Duration = Duration::from_secs(60 * 60);

/// A minute: the compressed list takes a second on a slow line, and a person who asks for it in
/// the settings waits at most this for a server that never ends its answer.
const LONGEST_ANSWER: Duration = Duration::from_secs(60);

/// Bytes in a megabyte, the unit the largest list is told in.
const MEGABYTE: usize = 1_000_000;

/// Thirty-two megabytes: the list has almost seven, so it can grow for years, and no answer takes
/// the memory of the daemon.
const LARGEST_LIST: usize = 32 * MEGABYTE;

/// Where the daemon asks for the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListAddress(Address);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Address {
    Public,
    Yours(Url),
}

impl ListAddress {
    /// The list LiteLLM publishes.
    pub const PUBLIC: Self = Self(Address::Public);

    /// The address of a list in the same form that a person or an organization keeps. Only
    /// `https`: who can change the list on its way can hide what a run costs.
    pub fn yours(raw: &str) -> Result<Self, IdError> {
        match Url::parse(raw.trim()) {
            Ok(url) if url.scheme() == "https" => Ok(Self(Address::Yours(url))),
            Ok(_) | Err(_) => Err(IdError::Invalid {
                kind: "address of a price list",
                value: raw.to_owned(),
                reason: "write an https address, such as https://prices.example/list.json",
            }),
        }
    }

    /// Where a configuration says to ask. `None` when it wants no connection, and when the address
    /// it names is none that can be asked: another list would price with what the person did not
    /// choose.
    #[must_use]
    pub fn of(source: &PriceSource) -> Option<Self> {
        match source {
            PriceSource::Public => Some(Self::PUBLIC),
            PriceSource::Off => None,
            PriceSource::Url(address) => Self::yours(address).ok(),
        }
    }

    fn url<'a>(&'a self, public: &'a str) -> &'a str {
        match &self.0 {
            Address::Public => public,
            Address::Yours(url) => url.as_str(),
        }
    }

    fn read(&self, list: &[u8]) -> Result<PriceList, UnreadableList> {
        match &self.0 {
            Address::Public => PriceList::read_public(list),
            Address::Yours(_) => PriceList::read(list),
        }
    }

    /// What the file knows it by. An address can hold a password.
    fn digest(&self, public: &str) -> Digest {
        Digest::of_bytes(self.url(public).as_bytes())
    }
}

/// Where the list in use comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListOrigin {
    /// The copy this Yunta was built with.
    BuiltIn,
    /// The public list.
    Public,
    /// The address the configuration names.
    Yours,
}

/// Why a question brought no list. It reads as the end of a sentence and names no address.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NoList {
    #[error("the daemon cannot connect: {0}")]
    NoClient(String),
    #[error("the server did not answer: {0}")]
    Unreachable(String),
    #[error("the server took more than {} seconds", LONGEST_ANSWER.as_secs())]
    TooSlow,
    #[error("the server answered with status {0}")]
    Refused(u16),
    #[error("the list has more than {} MB", LARGEST_LIST / MEGABYTE)]
    TooLarge,
    #[error("the answer is not the list: {0}")]
    Unreadable(#[from] UnreadableList),
}

/// What a server says to a question for the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer<List> {
    /// The list is the one the question named.
    Unchanged,
    New {
        list: List,
        /// What names this list in the next question.
        etag: Option<String>,
    },
}

/// Who asks a server for the list.
pub trait ListClient: Send + Sync {
    /// The host supplies the public endpoint. Its URL also scopes the cached ETag.
    fn public_url(&self) -> &str;

    /// Asks for the list at `address`. `known` is the ETag of the one the daemon has from there.
    fn ask<'a>(
        &'a self,
        address: &'a str,
        known: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Answer<Vec<u8>>, NoList>>;
}

/// The client that asks over the network, and only over TLS, wherever a server sends it on to.
pub struct HttpsListClient {
    public: &'static str,
    client: Result<reqwest::Client, NoList>,
    largest: usize,
}

impl HttpsListClient {
    /// Trusts what the daemon trusts. When it has no trust store, every question is answered with
    /// the reason.
    #[must_use]
    pub fn new(ca_bundle: &DaemonCaBundle, public: &'static str) -> Self {
        let client = ca_bundle
            .bundle()
            .map_err(|refusal| NoList::NoClient(refusal.into_inner().problem))
            .and_then(|bundle| {
                http_client_builder(bundle)
                    .and_then(|builder| builder.https_only(true).build())
                    .map_err(|err| NoList::NoClient(root_cause(err)))
            });
        Self {
            public,
            client,
            largest: LARGEST_LIST,
        }
    }

    async fn list(&self, address: &str, known: Option<&str>) -> Result<Answer<Vec<u8>>, NoList> {
        let client = self.client.as_ref().map_err(Clone::clone)?;
        let mut question = client.get(address).header(ACCEPT_ENCODING, "gzip");
        if let Some(known) = known.and_then(|known| HeaderValue::from_str(known).ok()) {
            question = question.header(IF_NONE_MATCH, known);
        }
        let unreachable = |err| NoList::Unreachable(root_cause(err));
        let mut answer = question.send().await.map_err(unreachable)?;
        match answer.status() {
            StatusCode::OK => {}
            StatusCode::NOT_MODIFIED => return Ok(Answer::Unchanged),
            status => return Err(NoList::Refused(status.as_u16())),
        }
        let header = |name| {
            let value = answer.headers().get(name)?;
            value.to_str().ok().map(str::to_owned)
        };
        let etag = header(ETAG);
        let compressed = header(CONTENT_ENCODING).is_some_and(|it| it.eq_ignore_ascii_case("gzip"));
        let mut list = Vec::new();
        while let Some(chunk) = answer.chunk().await.map_err(unreachable)? {
            if list.len().saturating_add(chunk.len()) > self.largest {
                return Err(NoList::TooLarge);
            }
            list.extend_from_slice(&chunk);
        }
        if compressed {
            list = yunta_blocking::run(|| unpacked(&list, self.largest))?;
        }
        Ok(Answer::New { list, etag })
    }
}

impl ListClient for HttpsListClient {
    fn public_url(&self) -> &str {
        self.public
    }

    fn ask<'a>(
        &'a self,
        address: &'a str,
        known: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Answer<Vec<u8>>, NoList>> {
        Box::pin(self.list(address, known))
    }
}

/// What went wrong under `err`, which itself says only that a request failed, for which address.
fn root_cause(err: reqwest::Error) -> String {
    let err = err.without_url();
    let mut cause: &dyn std::error::Error = &err;
    while let Some(under) = cause.source() {
        cause = under;
    }
    cause.to_string()
}

/// The list in `gzip`. It is not trusted to be of the size it says.
fn unpacked(gzip: &[u8], largest: usize) -> Result<Vec<u8>, NoList> {
    let one_too_many = u64::try_from(largest).unwrap_or(u64::MAX).saturating_add(1);
    let mut list = Vec::new();
    flate2::read::GzDecoder::new(gzip)
        .take(one_too_many)
        .read_to_end(&mut list)
        .map_err(|err| UnreadableList::NotAList(err.to_string()))?;
    if list.len() > largest {
        return Err(NoList::TooLarge);
    }
    Ok(list)
}

/// Asks for the list at `address` once, and reads it. `known` is the ETag of the one the caller
/// has from there.
pub async fn download(
    client: &dyn ListClient,
    address: &ListAddress,
    known: Option<&str>,
) -> Result<Answer<PriceList>, NoList> {
    let answer = tokio::time::timeout(
        LONGEST_ANSWER,
        client.ask(address.url(client.public_url()), known),
    );
    match answer.await.map_err(|_| NoList::TooSlow)?? {
        Answer::Unchanged if known.is_none() => {
            Err(NoList::Refused(StatusCode::NOT_MODIFIED.as_u16()))
        }
        Answer::Unchanged => Ok(Answer::Unchanged),
        Answer::New { list, etag } => {
            let list = yunta_blocking::run(|| address.read(&list))?;
            Ok(Answer::New { list, etag })
        }
    }
}

/// The copy of the public list this Yunta was built with.
#[must_use]
pub(crate) fn built_in() -> PriceListCopy {
    serde_json::from_str(BUILT_IN).unwrap_or_else(|_| PriceListCopy {
        checked_at: Timestamp::from_millis(0),
        prices: PriceList::default(),
    })
}

/// The file: a list with where it comes from.
#[derive(Serialize, Deserialize)]
struct KeptList<List> {
    address: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    checked_at: Timestamp,
    prices: List,
}

/// The list in use.
#[derive(Debug)]
struct ListInUse {
    /// The address that gave it. `None` for the one built in.
    address: Option<Digest>,
    etag: Option<String>,
    /// When it was last what its address answers.
    checked_at: Timestamp,
    prices: Arc<PriceList>,
}

impl ListInUse {
    /// The one an earlier daemon left in `file`, unless this Yunta was built with a newer public
    /// one. A file that does not read as a list is as good as none.
    fn open(file: &Path, public: &str) -> Self {
        let kept = std::fs::read(file)
            .ok()
            .and_then(|json| serde_json::from_slice::<KeptList<PriceList>>(&json).ok())
            .filter(|kept| !kept.prices.is_empty())
            .map(|kept| Self {
                address: Some(kept.address),
                etag: kept.etag,
                checked_at: kept.checked_at,
                prices: Arc::new(kept.prices),
            });
        let built_in = Self::from(built_in());
        match kept {
            Some(kept)
                if kept.origin(public) == ListOrigin::Yours
                    || kept.checked_at >= built_in.checked_at =>
            {
                kept
            }
            Some(_) | None => built_in,
        }
    }

    fn origin(&self, public: &str) -> ListOrigin {
        match &self.address {
            None => ListOrigin::BuiltIn,
            Some(address) if *address == ListAddress::PUBLIC.digest(public) => ListOrigin::Public,
            Some(_) => ListOrigin::Yours,
        }
    }

    /// What names this list at `address`. `None` when it comes from elsewhere.
    fn etag_at(&self, address: &Digest) -> Option<String> {
        let is_from_there = self.address.as_ref() == Some(address);
        self.etag.clone().filter(|_| is_from_there)
    }
}

impl From<PriceListCopy> for ListInUse {
    fn from(copy: PriceListCopy) -> Self {
        Self {
            address: None,
            etag: None,
            checked_at: copy.checked_at,
            prices: Arc::new(copy.prices),
        }
    }
}

/// The last question that brought no list, since the last one that was answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FailedQuestion {
    pub at: Timestamp,
    pub why: NoList,
}

/// What a screen says about the prices in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListState {
    pub origin: ListOrigin,
    /// When it was last what providers publish.
    pub checked_at: Timestamp,
    /// Whether the daemon asks for a newer one.
    pub asks: bool,
    pub failed: Option<FailedQuestion>,
}

#[derive(Debug)]
struct State {
    /// `None` when the person wants no connection.
    address: Option<ListAddress>,
    list: ListInUse,
    failed: Option<FailedQuestion>,
    /// The models that made the daemon ask before the list was due, and when.
    asked_for: BTreeMap<String, Timestamp>,
    /// Whether somebody wants the list before it is due, since the last question began.
    wanted: bool,
}

struct Shared {
    state: Mutex<State>,
    client: Arc<dyn ListClient>,
    clock: Clock,
    /// `None` keeps nothing.
    file: Option<PathBuf>,
    /// Held while a server is asked, so an older answer never replaces a newer one.
    asking: tokio::sync::Mutex<()>,
    /// Wakes [`PriceFeed::keep_fresh`] for [`State::wanted`].
    woken: Notify,
}

/// The prices of a daemon. One for all its projects: a clone is the same feed.
#[derive(Clone)]
pub struct PriceFeed(Arc<Shared>);

impl std::fmt::Debug for PriceFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PriceFeed").field(&self.0.state).finish()
    }
}

impl PriceFeed {
    /// The feed of the daemon of `data_dir`, with the list it has there. It asks nobody until
    /// [`Self::keep_fresh`] runs, and never without an `address`.
    #[must_use]
    pub fn open(
        data_dir: &Path,
        address: Option<ListAddress>,
        client: Arc<dyn ListClient>,
        clock: Clock,
    ) -> Self {
        let file = data_dir.join(FILE);
        let list = ListInUse::open(&file, client.public_url());
        Self::with(address, list, client, clock, Some(file))
    }

    /// A feed that prices with `prices` for good, for a test.
    #[must_use]
    pub fn fixed(prices: PriceList) -> Self {
        struct Nobody;
        impl ListClient for Nobody {
            fn public_url(&self) -> &str {
                ""
            }

            fn ask<'a>(
                &'a self,
                _address: &'a str,
                _known: Option<&'a str>,
            ) -> BoxFuture<'a, Result<Answer<Vec<u8>>, NoList>> {
                let why = NoList::NoClient("its prices are fixed".to_owned());
                Box::pin(std::future::ready(Err(why)))
            }
        }
        let checked_at = Timestamp::example();
        let list = ListInUse::from(PriceListCopy { checked_at, prices });
        Self::with(
            None,
            list,
            Arc::new(Nobody),
            Arc::new(Timestamp::example),
            None,
        )
    }

    fn with(
        address: Option<ListAddress>,
        list: ListInUse,
        client: Arc<dyn ListClient>,
        clock: Clock,
        file: Option<PathBuf>,
    ) -> Self {
        Self(Arc::new(Shared {
            state: Mutex::new(State {
                address,
                list,
                failed: None,
                asked_for: BTreeMap::new(),
                wanted: false,
            }),
            client,
            clock,
            file,
            asking: tokio::sync::Mutex::default(),
            woken: Notify::new(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The published prices, as this daemon has them.
    #[must_use]
    pub fn prices(&self) -> Arc<PriceList> {
        Arc::clone(&self.state().list.prices)
    }

    #[must_use]
    pub(crate) fn list_state(&self) -> ListState {
        let state = self.state();
        ListState {
            origin: state.list.origin(self.0.client.public_url()),
            checked_at: state.list.checked_at,
            asks: state.address.is_some(),
            failed: state.failed.clone(),
        }
    }

    /// Who prices what `model` used, as [`prices::cost`] decides it with the published prices
    /// this daemon has. A model they lack makes [`Self::keep_fresh`] ask for them again, once a
    /// day for each model.
    #[must_use]
    pub fn cost(
        &self,
        yours: &BTreeMap<String, Rate>,
        model: Option<&str>,
        reported: Option<Usd>,
        context: u64,
        speed: Speed,
    ) -> Cost {
        let published = self.prices();
        let cost = prices::cost(yours, &published, model, reported, context, speed);
        let lacking = match cost {
            Cost::Yours { .. } | Cost::Published { .. } => false,
            Cost::Reported { rate, .. } => rate.is_none(),
            Cost::Unpriced => true,
        };
        if let Some(model) = model.filter(|_| lacking) {
            self.ask_early_for(model);
        }
        cost
    }

    fn ask_early_for(&self, model: &str) {
        let now = (self.0.clock)();
        let mut state = self.state();
        if state.address.is_none() {
            return;
        }
        state
            .asked_for
            .retain(|_, at| is_within(now, *at, FRESH_FOR_MS));
        if !state.asked_for.contains_key(model) {
            state.asked_for.insert(model.to_owned(), now);
            state.wanted = true;
            self.0.woken.notify_one();
        }
    }

    /// Asks at `address` from here on, and soon when it is another one. Without one no connection
    /// opens, and the list in use stays.
    fn ask_at(&self, address: Option<ListAddress>) {
        let mut state = self.state();
        if state.address == address {
            return;
        }
        state.address = address;
        state.failed = None;
        state.wanted = state.address.is_some();
        self.0.woken.notify_one();
    }

    /// Keeps the list fresh for as long as it is polled: the daemon runs it beside its work.
    pub async fn keep_fresh(self) {
        loop {
            self.refresh().await;
            loop {
                let asks = tokio::select! {
                    () = self.0.woken.notified() => self.state().wanted,
                    () = tokio::time::sleep(LOOKS_EVERY) => self.is_due(),
                };
                if asks {
                    break;
                }
            }
        }
    }

    /// Whether somebody wants the list, the last question failed or the list in use is old.
    fn is_due(&self) -> bool {
        let state = self.state();
        state.wanted
            || state.failed.is_some()
            || !is_within((self.0.clock)(), state.list.checked_at, FRESH_FOR_MS)
    }

    /// Whether the list in use is old and nobody tried to replace it in the last hour: who opens a
    /// screen with no network waits for it once, not every time.
    fn is_worth_asking_for(&self) -> bool {
        let now = (self.0.clock)();
        let state = self.state();
        let tried = state.failed.as_ref().is_some_and(|failed| {
            let ago = now.as_millis().saturating_sub(failed.at.as_millis());
            u64::try_from(ago).is_ok_and(|ago| Duration::from_millis(ago) < LOOKS_EVERY)
        });
        !tried && !is_within(now, state.list.checked_at, FRESH_FOR_MS)
    }

    /// Asks for the list and waits for the answer, for a person who wants the latest prices.
    /// What came of it is in `list_state`.
    pub async fn refresh(&self) {
        let _alone = self.0.asking.lock().await;
        let (address, known) = {
            let mut state = self.state();
            state.wanted = false;
            let Some(address) = state.address.clone() else {
                return;
            };
            let known = state
                .list
                .etag_at(&address.digest(self.0.client.public_url()));
            (address, known)
        };
        let answer = download(self.0.client.as_ref(), &address, known.as_deref()).await;
        if self.take(&address, answer) {
            if let Err(err) = yunta_blocking::run(|| self.write()) {
                tracing::warn!("cannot keep the prices for the next daemon: {err}");
            }
        }
    }

    /// Takes what `address` answered, and says whether there is something to keep. Nothing when
    /// the person chose another address, or none, since the question.
    fn take(&self, address: &ListAddress, answer: Result<Answer<PriceList>, NoList>) -> bool {
        let now = (self.0.clock)();
        let mut state = self.state();
        if state.address.as_ref() != Some(address) {
            return false;
        }
        match answer {
            Ok(Answer::Unchanged) => state.list.checked_at = now,
            Ok(Answer::New { list, etag }) => {
                state.list = ListInUse {
                    address: Some(address.digest(self.0.client.public_url())),
                    etag,
                    checked_at: now,
                    prices: Arc::new(list),
                };
            }
            Err(why) => {
                state.failed = Some(FailedQuestion { at: now, why });
                return false;
            }
        }
        state.failed = None;
        true
    }

    /// Writes the list whole, in a file only the account reads, over the one before.
    fn write(&self) -> std::io::Result<()> {
        let Some((file, dir)) = self
            .0
            .file
            .as_deref()
            .and_then(|it| Some((it, it.parent()?)))
        else {
            return Ok(());
        };
        let json = {
            let state = self.state();
            let Some(address) = state.list.address.clone() else {
                return Ok(());
            };
            serde_json::to_vec(&KeptList {
                address,
                etag: state.list.etag.clone(),
                checked_at: state.list.checked_at,
                prices: state.list.prices.as_ref(),
            })?
        };
        let mut whole = tempfile::NamedTempFile::new_in(dir)?;
        whole.write_all(&json)?;
        whole.persist(file).map_err(|err| err.error)?;
        Ok(())
    }
}

/// What puts a price on what a run uses, as the configuration is when it is made. One is made for
/// each amount to price, so a rate a person sets holds from the next request on.
#[derive(Debug, Clone)]
pub(crate) struct Pricing {
    feed: PriceFeed,
    yours: BTreeMap<String, Rate>,
}

impl Pricing {
    /// With the rates of `config` over what `feed` has, which asks where `config` says from here
    /// on.
    pub(crate) fn of(feed: PriceFeed, config: &PricesConfig) -> Self {
        feed.ask_at(ListAddress::of(&config.source));
        Self {
            feed,
            yours: config.models.clone(),
        }
    }

    /// Who prices what `model` used, as [`PriceFeed::cost`] decides it.
    pub(crate) fn cost(
        &self,
        model: Option<&str>,
        reported: Option<Usd>,
        context: u64,
        speed: Speed,
    ) -> Cost {
        (self.feed).cost(&self.yours, model, reported, context, speed)
    }

    /// Asks for the published list when `refresh` says so, and waits for it. What came of it is in
    /// [`Self::list_state`].
    pub(crate) async fn look_for_newer(&self, refresh: Refresh) {
        let asks = match refresh {
            Refresh::Never => false,
            Refresh::WhenOld => self.feed.is_worth_asking_for(),
            Refresh::Now => true,
        };
        if asks {
            self.feed.refresh().await;
        }
    }

    pub(crate) fn list_state(&self) -> ListState {
        self.feed.list_state()
    }

    /// Who prices `model` and each rate it has, as [`Price::by_context`] lists them. A rate of the
    /// person holds for every context. Not [`Self::cost`], which makes the daemon ask for a model
    /// the list lacks: nothing used this one.
    pub(crate) fn rates_of(&self, model: &str) -> (CostSource, Vec<(Option<u64>, Rate)>) {
        let published = self.feed.prices();
        let cost = prices::cost(
            &self.yours,
            &published,
            Some(model),
            None,
            0,
            Speed::Standard,
        );
        let rates = match &cost {
            Cost::Yours { rate } => vec![(None, *rate)],
            Cost::Published { .. } | Cost::Reported { .. } => {
                let price = published.price(model);
                price.map(Price::by_context).unwrap_or_default()
            }
            Cost::Unpriced => Vec::new(),
        };
        (cost.source(), rates)
    }

    /// Whether what `model` uses costs something before its CLI says anything of it.
    pub(crate) fn has_a_price(&self, model: &str) -> bool {
        self.cost(Some(model), None, 0, Speed::Standard) != Cost::Unpriced
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;
    use serde_json::json;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use yunta_sandbox::ca_bundle::CaBundle;

    use super::*;

    const HOUR: Duration = Duration::from_secs(60 * 60);
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    const PUBLIC_LIST: &str = "https://public.example/list.json";
    const OWN: &str = "https://prices.example/list.json";

    /// A list in LiteLLM's form where `claude-haiku-5-5` costs `dollars` for a million tokens.
    fn list(dollars: f64) -> Vec<u8> {
        let model = |vendor: &str, dollars: f64| {
            let price = dollars / 1e6;
            json!({
                "litellm_provider": vendor, "mode": "chat",
                "input_cost_per_token": price, "output_cost_per_token": price,
            })
        };
        let list = json!({
            "claude-haiku-5-5": model("anthropic", dollars),
            "gpt-6.2-sol": model("openai", 2.0),
            "gemini/gemini-4-neon": model("gemini", 3.0),
        });
        list.to_string().into_bytes()
    }

    #[derive(Clone)]
    enum Serves {
        List(Vec<u8>, &'static str),
        Fails(NoList),
        /// The list, once the test lets it go.
        Late(Vec<u8>, Arc<Notify>),
        Nothing,
    }

    type Question = (String, Option<String>);

    /// A server in the place of the network, which tells the test each question it gets.
    struct Server {
        serves: Mutex<Serves>,
        questions: mpsc::UnboundedSender<Question>,
    }

    impl Server {
        fn serving(serves: Serves) -> (Arc<Self>, mpsc::UnboundedReceiver<Question>) {
            let (questions, asked) = mpsc::unbounded_channel();
            let serves = Mutex::new(serves);
            (Arc::new(Self { serves, questions }), asked)
        }

        fn serves(&self, serves: Serves) {
            *self.serves.lock().unwrap() = serves;
        }
    }

    impl ListClient for Server {
        fn public_url(&self) -> &str {
            PUBLIC_LIST
        }

        fn ask<'a>(
            &'a self,
            address: &'a str,
            known: Option<&'a str>,
        ) -> BoxFuture<'a, Result<Answer<Vec<u8>>, NoList>> {
            let question = (address.to_owned(), known.map(str::to_owned));
            self.questions.send(question).unwrap();
            let serves = self.serves.lock().unwrap().clone();
            Box::pin(async move {
                match serves {
                    Serves::List(_, etag) if known == Some(etag) => Ok(Answer::Unchanged),
                    Serves::List(list, etag) => {
                        let etag = Some(etag.to_owned());
                        Ok(Answer::New { list, etag })
                    }
                    Serves::Fails(why) => Err(why),
                    Serves::Late(list, let_go) => {
                        let_go.notified().await;
                        Ok(Answer::New { list, etag: None })
                    }
                    Serves::Nothing => std::future::pending().await,
                }
            })
        }
    }

    /// A clock that goes with the time of the runtime, from an hour after the built-in copy.
    fn clock() -> Clock {
        let from = built_in().checked_at.saturating_add_millis(3_600_000);
        let started = tokio::time::Instant::now();
        Arc::new(move || {
            let passed = started.elapsed().as_millis();
            from.saturating_add_millis(i64::try_from(passed).unwrap())
        })
    }

    fn open(data: &Path, address: Option<ListAddress>, server: &Arc<Server>) -> PriceFeed {
        let client: Arc<dyn ListClient> = Arc::clone(server) as _;
        PriceFeed::open(data, address, client, clock())
    }

    fn haiku(feed: &PriceFeed) -> String {
        let prices = feed.prices();
        let price = prices.price("claude-haiku-5-5").unwrap();
        price.rate(1, Speed::Standard).input.write()
    }

    fn cost_of(feed: &PriceFeed, model: &str) -> Cost {
        feed.cost(&BTreeMap::new(), Some(model), None, 1, Speed::Standard)
    }

    fn public(etag: Option<&str>) -> Question {
        (PUBLIC_LIST.to_owned(), etag.map(str::to_owned))
    }

    fn rate(dollars: [&str; 5]) -> Rate {
        let [input, cache_read, cache_write, cache_write_1h, output] =
            dollars.map(|amount| Usd::parse(amount).unwrap());
        Rate {
            input,
            cache_read,
            cache_write,
            cache_write_1h,
            output,
        }
    }

    /// Dollars for a million tokens of input, cache read, cache write, one-hour write and output,
    /// as each provider has them on its page.
    #[test]
    fn the_built_in_copy_has_the_prices_providers_publish() {
        let prices = built_in().prices;
        for (id, context, dollars) in [
            ("claude-fable-5-2", 900_000, ["8", "0.20", "10", "16", "40"]),
            (
                "claude-haiku-5-5",
                100_000,
                ["0.10", "0.01", "0.125", "0.20", "0.50"],
            ),
            (
                "claude-haiku-5-5",
                100_001,
                ["0.50", "0.05", "0.625", "1", "2.50"],
            ),
            ("gpt-6.2-sol", 272_000, ["2", "0.10", "2.50", "2.50", "10"]),
            ("gpt-6.2-sol", 272_001, ["4", "0.20", "5", "5", "15"]),
            ("gpt-6.3-astra", 272_000, ["8", "0.40", "10", "10", "40"]),
            ("gpt-6.3-astra", 272_001, ["16", "0.80", "20", "20", "60"]),
            ("gemini-4-neon", 1, ["3", "0.15", "3", "3", "15"]),
            ("gemini-4-carbon", 1, ["4", "0.20", "4", "4", "20"]),
        ] {
            let price = prices.price(id).unwrap();
            let found = price.rate(context, Speed::Standard);
            assert_eq!(found, rate(dollars), "{id} with {context} tokens");
        }
        for family in ["auto", "opus", "fable", "haiku", "sonnet", "gpt", "gemini"] {
            assert_eq!(prices.price(family), None, "{family}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_downloaded_list_replaces_the_built_in_one_and_outlives_the_daemon() {
        let data = tempfile::tempdir().unwrap();
        let (server, mut asked) = Server::serving(Serves::List(list(7.0), "first"));
        let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
        assert_eq!(feed.list_state().origin, ListOrigin::BuiltIn);
        assert_eq!(feed.list_state().checked_at, built_in().checked_at);
        assert_eq!(haiku(&feed), "$0.10");

        feed.refresh().await;
        assert_eq!(asked.recv().await, Some(public(None)));
        assert_eq!(haiku(&feed), "$7");
        let state = feed.list_state();
        assert_eq!((state.origin, state.failed), (ListOrigin::Public, None));

        let next = open(data.path(), Some(ListAddress::PUBLIC), &server);
        assert_eq!(haiku(&next), "$7");
        assert_eq!(next.list_state().origin, ListOrigin::Public);
        assert_eq!(next.list_state().checked_at, state.checked_at);
        next.refresh().await;
        assert_eq!(asked.recv().await, Some(public(Some("first"))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_that_did_not_change_is_only_newer() {
        let data = tempfile::tempdir().unwrap();
        let (server, _asked) = Server::serving(Serves::List(list(7.0), "first"));
        let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
        feed.refresh().await;
        let before = feed.list_state().checked_at;

        tokio::time::advance(HOUR).await;
        feed.refresh().await;
        let after = feed.list_state().checked_at;
        assert_eq!(after, before.saturating_add_millis(3_600_000));
        assert_eq!(haiku(&feed), "$7");
        let next = open(data.path(), None, &server);
        assert_eq!(next.list_state().checked_at, after);
        assert_eq!(haiku(&next), "$7");
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_that_is_no_list_leaves_the_one_before_and_says_why() {
        let data = tempfile::tempdir().unwrap();
        let (server, _asked) = Server::serving(Serves::List(list(7.0), "first"));
        let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
        feed.refresh().await;
        let before = feed.list_state();

        let without_openai = String::from_utf8(list(9.0)).unwrap();
        let without_openai = without_openai.replace("\"openai\"", "\"another\"");
        for (serves, why) in [
            (
                Serves::Fails(NoList::Refused(503)),
                "the server answered with status 503",
            ),
            (
                Serves::List(b"<html>".to_vec(), "page"),
                "the answer is not the list: it is not a list of prices: expected value at line 1 column 1",
            ),
            (
                Serves::List(without_openai.into_bytes(), "part"),
                "the answer is not the list: it has no price for any OpenAI model",
            ),
            (Serves::Nothing, "the server took more than 60 seconds"),
        ] {
            server.serves(serves);
            feed.refresh().await;
            let state = feed.list_state();
            assert_eq!(state.failed.unwrap().why.to_string(), why);
            assert_eq!(state.checked_at, before.checked_at, "{why}");
            assert_eq!(haiku(&feed), "$7", "{why}");
            assert_eq!(haiku(&open(data.path(), None, &server)), "$7", "{why}");
        }

        server.serves(Serves::List(list(8.0), "second"));
        feed.refresh().await;
        assert_eq!(feed.list_state().failed, None);
        assert_eq!(haiku(&feed), "$8");
    }

    #[tokio::test(start_paused = true)]
    async fn prices_are_read_while_a_server_takes_its_time() {
        let data = tempfile::tempdir().unwrap();
        let (server, mut asked) = Server::serving(Serves::Nothing);
        let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
        let asking = tokio::spawn(feed.clone().keep_fresh());
        asked.recv().await.unwrap();
        assert_eq!(haiku(&feed), "$0.10");
        assert!(matches!(
            cost_of(&feed, "claude-haiku-5-5"),
            Cost::Published { .. }
        ));
        asking.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_that_is_no_list_is_as_good_as_none() {
        let data = tempfile::tempdir().unwrap();
        let (server, _asked) = Server::serving(Serves::List(list(7.0), "first"));
        let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
        feed.refresh().await;
        let file = data.path().join(FILE);
        let whole = std::fs::read(&file).unwrap();

        for broken in [&b""[..], &b"{}"[..], &whole[..whole.len() / 2]] {
            std::fs::write(&file, broken).unwrap();
            let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
            assert_eq!(feed.list_state().origin, ListOrigin::BuiltIn);
            assert_eq!(haiku(&feed), "$0.10");
            feed.refresh().await;
            assert_eq!(haiku(&open(data.path(), None, &server)), "$7");
        }
    }

    /// A new Yunta brings a newer list than the one an old daemon left, but no newer list of
    /// yours.
    #[tokio::test(start_paused = true)]
    async fn the_newer_of_the_kept_and_the_built_in_list_is_used() {
        let own = ListAddress::yours(OWN).unwrap();
        for (address, origin) in [
            (ListAddress::PUBLIC, ListOrigin::BuiltIn),
            (own, ListOrigin::Yours),
        ] {
            let data = tempfile::tempdir().unwrap();
            let old = KeptList {
                address: address.digest(PUBLIC_LIST),
                etag: None,
                checked_at: built_in().checked_at.saturating_add_millis(-1),
                prices: PriceList::read(&list(7.0)).unwrap(),
            };
            let file = data.path().join(FILE);
            std::fs::write(&file, serde_json::to_vec(&old).unwrap()).unwrap();
            let (server, _asked) = Server::serving(Serves::Nothing);
            let feed = open(data.path(), None, &server);
            assert_eq!(feed.list_state().origin, origin);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_list_is_asked_for_at_the_start_and_once_a_day() {
        let data = tempfile::tempdir().unwrap();
        let (server, mut asked) = Server::serving(Serves::List(list(7.0), "first"));
        let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
        let started = tokio::time::Instant::now();
        let fresh = tokio::spawn(feed.keep_fresh());

        assert_eq!(asked.recv().await, Some(public(None)));
        assert_eq!(started.elapsed(), Duration::ZERO);
        for day in 1..=3 {
            assert_eq!(asked.recv().await, Some(public(Some("first"))));
            let since = started.elapsed();
            assert!(since >= DAY * day && since < DAY * day + HOUR, "{since:?}");
        }
        fresh.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_question_that_failed_is_asked_again_in_an_hour() {
        let data = tempfile::tempdir().unwrap();
        let why = NoList::Unreachable("no network".to_owned());
        let (server, mut asked) = Server::serving(Serves::Fails(why));
        let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
        let started = tokio::time::Instant::now();
        let fresh = tokio::spawn(feed.keep_fresh());
        for hour in 0..3 {
            asked.recv().await.unwrap();
            let since = started.elapsed();
            assert!(since >= HOUR * hour, "{since:?}");
            assert!(since < HOUR * (hour + 1), "{since:?}");
        }
        fresh.abort();
    }

    /// Whoever opens the prices waits for a server when the list is old and nobody just tried, and
    /// whoever asks for the newest waits always. A person with no network waits once an hour.
    #[tokio::test(start_paused = true)]
    async fn a_screen_waits_for_the_list_only_when_it_is_worth_it() {
        let data = tempfile::tempdir().unwrap();
        let (server, mut asked) = Server::serving(Serves::List(list(7.0), "first"));
        let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
        let pricing = Pricing::of(feed, &PricesConfig::default());
        let mut asks = async |refresh| {
            pricing.look_for_newer(refresh).await;
            asked.try_recv().is_ok()
        };
        assert!(
            !asks(Refresh::WhenOld).await,
            "the built-in one is of today"
        );
        tokio::time::advance(DAY).await;
        assert!(!asks(Refresh::Never).await);
        assert!(asks(Refresh::WhenOld).await, "the built-in one is old");
        assert!(!asks(Refresh::WhenOld).await, "it is of today");
        assert!(asks(Refresh::Now).await);

        tokio::time::advance(DAY).await;
        server.serves(Serves::Fails(NoList::Refused(503)));
        assert!(asks(Refresh::WhenOld).await);
        assert!(!asks(Refresh::WhenOld).await, "it just failed");
        tokio::time::advance(HOUR).await;
        assert!(asks(Refresh::WhenOld).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_model_without_a_price_asks_early_once_a_day() {
        let data = tempfile::tempdir().unwrap();
        let (server, mut asked) = Server::serving(Serves::List(list(7.0), "first"));
        let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
        let fresh = tokio::spawn(feed.clone().keep_fresh());
        asked.recv().await.unwrap();
        let quiet = Duration::from_secs(60);

        // A model with a price, one the person prices and a turn that names none ask nothing.
        assert!(matches!(
            cost_of(&feed, "gpt-6.2-sol"),
            Cost::Published { .. }
        ));
        let yours = BTreeMap::from([("claude-next".to_owned(), rate(["1"; 5]))]);
        let own = feed.cost(&yours, Some("claude-next"), None, 1, Speed::Standard);
        assert!(matches!(own, Cost::Yours { .. }));
        let unnamed = feed.cost(&yours, None, None, 1, Speed::Standard);
        assert_eq!(unnamed, Cost::Unpriced);
        assert!(tokio::time::timeout(quiet, asked.recv()).await.is_err());

        for model in ["claude-next", "gpt-next"] {
            assert_eq!(cost_of(&feed, model), Cost::Unpriced);
            let early = tokio::time::timeout(quiet, asked.recv()).await;
            assert_eq!(early.unwrap(), Some(public(Some("first"))), "{model}");
            assert_eq!(cost_of(&feed, model), Cost::Unpriced);
            let again = tokio::time::timeout(quiet, asked.recv()).await;
            assert!(again.is_err(), "{model} asked twice in a day");
        }

        // The day after, it asks again, beside the question of every day.
        asked.recv().await.unwrap();
        tokio::time::advance(HOUR).await;
        assert_eq!(cost_of(&feed, "claude-next"), Cost::Unpriced);
        let early = tokio::time::timeout(quiet, asked.recv()).await;
        assert_eq!(early.unwrap(), Some(public(Some("first"))));
        fresh.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn no_connection_opens_without_an_address() {
        let data = tempfile::tempdir().unwrap();
        let (server, mut asked) = Server::serving(Serves::List(list(7.0), "first"));
        let feed = open(data.path(), None, &server);
        let fresh = tokio::spawn(feed.clone().keep_fresh());
        assert_eq!(cost_of(&feed, "claude-next"), Cost::Unpriced);
        feed.refresh().await;
        assert!(tokio::time::timeout(DAY * 3, asked.recv()).await.is_err());
        assert_eq!(haiku(&feed), "$0.10");

        feed.ask_at(Some(ListAddress::PUBLIC));
        assert_eq!(asked.recv().await, Some(public(None)));
        feed.ask_at(None);
        assert!(tokio::time::timeout(DAY * 3, asked.recv()).await.is_err());
        fresh.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn another_address_is_asked_soon_and_as_one_that_never_answered() {
        let data = tempfile::tempdir().unwrap();
        let (server, mut asked) = Server::serving(Serves::List(list(7.0), "same"));
        let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
        let fresh = tokio::spawn(feed.clone().keep_fresh());
        assert_eq!(asked.recv().await, Some(public(None)));

        let own = ListAddress::yours(OWN).unwrap();
        feed.ask_at(Some(own.clone()));
        let question = tokio::time::timeout(HOUR / 2, asked.recv()).await.unwrap();
        assert_eq!(question, Some((OWN.to_owned(), None)));
        fresh.abort();
        feed.refresh().await;
        assert_eq!(feed.list_state().origin, ListOrigin::Yours);

        let next = open(data.path(), Some(own), &server);
        assert_eq!(next.list_state().origin, ListOrigin::Yours);
        let kept = std::fs::read_to_string(data.path().join(FILE)).unwrap();
        assert!(
            !kept.contains("prices.example"),
            "an address can be private"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_that_comes_after_another_address_is_dropped() {
        let data = tempfile::tempdir().unwrap();
        for (then, haiku_costs) in [(None, "$0.10"), (Some(ListAddress::PUBLIC), "$7")] {
            let let_go = Arc::new(Notify::new());
            let late = Serves::Late(list(7.0), Arc::clone(&let_go));
            let (server, mut asked) = Server::serving(late);
            let feed = open(data.path(), Some(ListAddress::PUBLIC), &server);
            let asking = feed.clone();
            let asking = tokio::spawn(async move { asking.refresh().await });
            asked.recv().await.unwrap();
            feed.ask_at(then);
            let_go.notify_one();
            asking.await.unwrap();
            assert_eq!(haiku(&feed), haiku_costs);
        }
    }

    #[test]
    fn a_list_of_yours_has_an_https_address() {
        for refused in [
            "",
            "off",
            "prices.example/list.json",
            "http://prices.example/list",
        ] {
            assert!(ListAddress::yours(refused).is_err(), "{refused}");
        }
        assert!(ListAddress::yours(" https://prices.example/list.json ").is_ok());
    }

    #[test]
    fn a_fixed_feed_prices_with_its_list() {
        let feed = PriceFeed::fixed(PriceList::read(&list(7.0)).unwrap());
        assert_eq!(haiku(&feed), "$7");
        assert_eq!(cost_of(&feed, "claude-next"), Cost::Unpriced);
    }

    /// Answers one request on this machine with `answer`, and gives back what was asked.
    async fn answered_once(answer: Vec<u8>) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/list.json", listener.local_addr().unwrap());
        let asked = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            stream.write_all(&answer).await.unwrap();
            String::from_utf8(request).unwrap().to_lowercase()
        });
        (address, asked)
    }

    /// The client of the daemon, except that it may talk to this machine without TLS.
    fn local_client(largest: usize) -> HttpsListClient {
        let client = http_client_builder(&CaBundle::default()).unwrap();
        HttpsListClient {
            public: PUBLIC_LIST,
            client: Ok(client.no_proxy().build().unwrap()),
            largest,
        }
    }

    fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let length = body.len();
        let head = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {length}\r\nconnection: close\r\n{headers}\r\n"
        );
        [head.as_bytes(), body].concat()
    }

    fn gzip(body: &[u8]) -> Vec<u8> {
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        packed.write_all(body).unwrap();
        packed.finish().unwrap()
    }

    #[tokio::test]
    async fn the_client_names_the_list_it_has_and_unpacks_the_new_one() {
        let headers = "etag: W/\"second\"\r\ncontent-encoding: gzip\r\n";
        let packed = response("200 OK", headers, &gzip(&list(7.0)));
        let (address, asked) = answered_once(packed).await;
        let client = local_client(LARGEST_LIST);
        let answer = client.ask(&address, Some("W/\"first\"")).await;
        let new = Answer::New {
            list: list(7.0),
            etag: Some("W/\"second\"".to_owned()),
        };
        assert_eq!(answer, Ok(new));
        let request = asked.await.unwrap();
        assert!(
            request.contains("if-none-match: w/\"first\"\r\n"),
            "{request}"
        );
        assert!(request.contains("accept-encoding: gzip\r\n"), "{request}");

        let plain = response("200 OK", "", &list(7.0));
        let (address, asked) = answered_once(plain).await;
        let new = Answer::New {
            list: list(7.0),
            etag: None,
        };
        assert_eq!(client.ask(&address, None).await, Ok(new));
        assert!(!asked.await.unwrap().contains("if-none-match"));
    }

    #[tokio::test]
    async fn the_client_tells_an_unchanged_list_from_a_refusal() {
        for (status, answer) in [
            ("304 Not Modified", Ok(Answer::Unchanged)),
            ("404 Not Found", Err(NoList::Refused(404))),
            ("500 Internal Server Error", Err(NoList::Refused(500))),
        ] {
            let (address, _asked) = answered_once(response(status, "", b"")).await;
            let client = local_client(LARGEST_LIST);
            assert_eq!(client.ask(&address, Some("\"first\"")).await, answer);
        }
    }

    #[tokio::test]
    async fn the_client_takes_no_more_than_the_largest_list() {
        /// Small, so the test sends little.
        const LARGEST: usize = 1_000;
        let whole = vec![b' '; LARGEST];
        let larger = vec![b' '; LARGEST + 1];
        let packed = "content-encoding: gzip\r\n";
        for (answer, fits) in [
            (response("200 OK", "", &whole), true),
            (response("200 OK", "", &larger), false),
            (response("200 OK", packed, &gzip(&whole)), true),
            (response("200 OK", packed, &gzip(&larger)), false),
        ] {
            let (address, _asked) = answered_once(answer).await;
            let answer = local_client(LARGEST).ask(&address, None).await;
            if fits {
                assert!(matches!(answer, Ok(Answer::New { .. })), "{answer:?}");
            } else {
                assert_eq!(answer, Err(NoList::TooLarge));
            }
        }
    }

    #[tokio::test]
    async fn the_client_of_the_daemon_never_asks_without_tls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/list.json", listener.local_addr().unwrap());
        let client = HttpsListClient::new(&DaemonCaBundle::default(), PUBLIC_LIST);
        let refused = client.ask(&address, None).await.unwrap_err();
        assert!(matches!(refused, NoList::Unreachable(_)), "{refused}");
        assert!(!refused.to_string().contains("127.0.0.1"), "{refused}");
        assert!(listener.accept().now_or_never().is_none(), "it connected");
    }
}
