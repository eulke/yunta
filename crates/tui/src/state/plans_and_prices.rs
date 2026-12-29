//! What is left of the plans of a person and what each model costs, as Providers shows them.
//!
//! The daemon has an answer at hand, but a new one can wait for a CLI or for a download. So the
//! screen asks for what the daemon has, then for what is missing or old, and for all of it again
//! when a person does. What was read stays while the next answer comes, and when none does.

use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Refresh;
use yunta_protocol::usage::{ProviderPricesView, ProviderQuotasView};

use super::{ScreenId, TuiApp};
use crate::intent::Effect;

/// The last answer to a question that is asked again.
#[derive(Debug, Clone)]
pub struct Latest<T> {
    pub read: Option<T>,
    /// Why the last question has no answer.
    pub error: Option<String>,
    /// The question it waits for: an answer to an older one says less.
    asked: Option<Refresh>,
}

impl<T> Default for Latest<T> {
    fn default() -> Self {
        Self {
            read: None,
            error: None,
            asked: None,
        }
    }
}

impl<T> Latest<T> {
    fn ask(&mut self, refresh: Refresh) -> Refresh {
        self.asked = Some(refresh);
        refresh
    }

    /// The question of who comes to look.
    fn opened(&mut self) -> Refresh {
        self.ask(if self.read.is_none() {
            Refresh::Never
        } else {
            Refresh::WhenOld
        })
    }

    /// Takes the answer to `refresh`, and returns the next question when it only said what the
    /// daemon had.
    fn answered(&mut self, refresh: Refresh, answer: Result<T, ProtocolError>) -> Option<Refresh> {
        if self.asked != Some(refresh) {
            return None;
        }
        self.asked = None;
        match answer {
            Ok(read) => {
                self.read = Some(read);
                self.error = None;
            }
            Err(error) => {
                self.error = Some(yunta_render::views::present_error(&error).inline_text())
            }
        }
        (refresh == Refresh::Never && self.error.is_none()).then(|| self.ask(Refresh::WhenOld))
    }
}

impl TuiApp {
    pub(super) fn read_plans_and_prices(&mut self) -> [Effect; 2] {
        let (quotas, prices) = (self.quotas.opened(), self.prices.opened());
        [
            Effect::GetProviderQuotas { refresh: quotas },
            Effect::GetProviderPrices { refresh: prices },
        ]
    }

    pub(super) fn refresh_plans_and_prices(&mut self) -> [Effect; 2] {
        let refresh = Refresh::Now;
        self.quotas.ask(refresh);
        self.prices.ask(refresh);
        [
            Effect::GetProviderQuotas { refresh },
            Effect::GetProviderPrices { refresh },
        ]
    }

    pub(super) fn take_quotas(
        &mut self,
        refresh: Refresh,
        answer: Result<ProviderQuotasView, ProtocolError>,
    ) -> Option<Effect> {
        let next = self.quotas.answered(refresh, answer);
        self.while_shown(next.map(|refresh| Effect::GetProviderQuotas { refresh }))
    }

    pub(super) fn take_prices(
        &mut self,
        refresh: Refresh,
        answer: Result<ProviderPricesView, ProtocolError>,
    ) -> Option<Effect> {
        let next = self.prices.answered(refresh, answer);
        self.while_shown(next.map(|refresh| Effect::GetProviderPrices { refresh }))
    }

    /// `next`, unless the person left the screen it is for.
    fn while_shown(&self, next: Option<Effect>) -> Option<Effect> {
        next.filter(|_| self.screen == ScreenId::Providers)
    }
}

#[cfg(test)]
mod tests {
    use yunta_domain::id::ProviderId;
    use yunta_protocol::usage::ProviderQuotaView;

    use super::*;
    use crate::intent::News;

    fn quotas(provider: &str) -> ProviderQuotasView {
        ProviderQuotasView {
            providers: vec![ProviderQuotaView {
                provider: ProviderId::parse(provider).expect("a provider"),
                provider_name: provider.into(),
                cli: None,
                billing: None,
                windows: Vec::new(),
                read_at: None,
                note: None,
                not_installed: false,
            }],
        }
    }

    fn answered(
        app: &mut TuiApp,
        refresh: Refresh,
        answer: Result<ProviderQuotasView, ProtocolError>,
    ) -> Vec<Effect> {
        app.apply_news(News::ProviderQuotasRead { refresh, answer })
    }

    fn failed() -> ProtocolError {
        ProtocolError::invalid("the CLI said nothing", "Try again in a moment.")
    }

    #[test]
    fn what_the_daemon_has_shows_before_what_it_has_to_look_for() {
        let mut app = TuiApp::new();
        app.screen = ScreenId::Providers;
        let asked = |refresh| Effect::GetProviderQuotas { refresh };
        let [first, _] = app.read_plans_and_prices();
        assert_eq!(first, asked(Refresh::Never));

        let next = answered(&mut app, Refresh::Never, Ok(quotas("claude")));
        assert_eq!(app.quotas.read, Some(quotas("claude")));
        assert_eq!(next, [asked(Refresh::WhenOld)]);
        let next = answered(&mut app, Refresh::WhenOld, Ok(quotas("codex")));
        assert_eq!(app.quotas.read, Some(quotas("codex")));
        assert_eq!(next, []);

        // Who comes back has something to look at, so only what is old is read again.
        let [first, _] = app.read_plans_and_prices();
        assert_eq!(first, asked(Refresh::WhenOld));
    }

    #[test]
    fn an_answer_that_is_not_awaited_changes_nothing() {
        let mut app = TuiApp::new();
        app.screen = ScreenId::Providers;
        let _ = app.read_plans_and_prices();
        let _ = app.refresh_plans_and_prices();
        let late = answered(&mut app, Refresh::Never, Ok(quotas("claude")));
        assert_eq!((late, &app.quotas.read), (vec![], &None));
        let next = answered(&mut app, Refresh::Now, Ok(quotas("codex")));
        assert_eq!((next, &app.quotas.read), (vec![], &Some(quotas("codex"))));
    }

    #[test]
    fn what_was_read_stays_when_the_next_answer_fails() {
        let mut app = TuiApp::new();
        app.screen = ScreenId::Providers;
        let _ = app.read_plans_and_prices();
        let _ = answered(&mut app, Refresh::Never, Ok(quotas("claude")));
        let next = answered(&mut app, Refresh::WhenOld, Err(failed()));
        assert_eq!(next, []);
        assert_eq!(app.quotas.read, Some(quotas("claude")));
        assert_eq!(app.quotas.error.as_deref(), Some("Try again in a moment."));
        let _ = app.refresh_plans_and_prices();
        let _ = answered(&mut app, Refresh::Now, Ok(quotas("codex")));
        assert_eq!(app.quotas.error, None);
    }

    #[test]
    fn who_left_the_screen_asks_nothing_more() {
        let mut app = TuiApp::new();
        app.screen = ScreenId::Providers;
        let _ = app.read_plans_and_prices();
        app.screen = ScreenId::Runs;
        let next = answered(&mut app, Refresh::Never, Ok(quotas("claude")));
        assert_eq!(next, []);
    }
}
