//! What the Providers page knows of the plans of a person's accounts and of the prices of their
//! models.
//!
//! The page shows at once what the daemon kept, and it asks for what is old each time it comes up.
//! Both questions go out together, so [`Asked::kept`] gives way to what [`Asked::read`] brought:
//! waiting for the first answer to send the second would leave the page a round trip behind.

use yunta_protocol::usage::{ProviderPricesView, ProviderQuotasView};

/// The answer to one question of the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Asked<T> {
    pub(crate) answer: Option<T>,
    /// Why the last answer that asked for more than what was kept did not come.
    pub(crate) problem: Option<String>,
    is_read: bool,
}

impl<T> Default for Asked<T> {
    fn default() -> Self {
        Self {
            answer: None,
            problem: None,
            is_read: false,
        }
    }
}

impl<T> Asked<T> {
    /// What the daemon had at hand. One that has nothing answers an error, which says nothing.
    fn kept(&mut self, answer: Option<T>) {
        if !self.is_read {
            self.answer = answer.or(self.answer.take());
        }
    }

    /// What the daemon read again. One that fails leaves what is on the page.
    fn read(&mut self, answer: Result<T, String>) {
        self.is_read = true;
        match answer {
            Ok(answer) => {
                self.answer = Some(answer);
                self.problem = None;
            }
            Err(problem) => self.problem = Some(problem),
        }
    }
}

/// Which of the two questions an answer is to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Question {
    WhatIsKept,
    WhatIsOld,
}

/// The plans and the prices of the project the page is on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PlansAndPrices {
    project: Option<String>,
    pub(crate) plans: Asked<ProviderQuotasView>,
    pub(crate) prices: Asked<ProviderPricesView>,
    /// A person asked for newer published prices and they are on their way.
    pub(crate) updating: bool,
}

impl PlansAndPrices {
    /// The page comes up on `project`. What it knew of another one leaves.
    pub(crate) fn opened(&mut self, project: Option<&String>) {
        if self.project.as_ref() != project {
            *self = Self {
                project: project.cloned(),
                ..Self::default()
            };
        }
    }

    pub(crate) fn is_of(&self, project: Option<&String>) -> bool {
        self.project.as_ref() == project
    }

    pub(crate) fn plans_answered(
        &mut self,
        to: Question,
        answer: Result<ProviderQuotasView, String>,
    ) {
        match to {
            Question::WhatIsKept => self.plans.kept(answer.ok()),
            Question::WhatIsOld => self.plans.read(answer),
        }
    }

    pub(crate) fn prices_answered(
        &mut self,
        to: Question,
        answer: Result<ProviderPricesView, String>,
    ) {
        match to {
            Question::WhatIsKept => self.prices.kept(answer.ok()),
            Question::WhatIsOld => self.prices.read(answer),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prices(problem: &str) -> ProviderPricesView {
        ProviderPricesView {
            problem: Some(problem.to_owned()),
            ..ProviderPricesView::default()
        }
    }

    #[test]
    fn what_was_kept_never_replaces_what_was_read() {
        let mut page = PlansAndPrices::default();
        page.prices_answered(Question::WhatIsKept, Ok(prices("kept")));
        assert_eq!(page.prices.answer, Some(prices("kept")));
        page.prices_answered(Question::WhatIsOld, Ok(prices("read")));
        page.prices_answered(Question::WhatIsKept, Ok(prices("kept")));
        assert_eq!(page.prices.answer, Some(prices("read")));
    }

    #[test]
    fn a_refused_reading_leaves_the_page_and_says_why() {
        let mut page = PlansAndPrices::default();
        page.prices_answered(Question::WhatIsKept, Ok(prices("kept")));
        page.prices_answered(Question::WhatIsOld, Err("no network".to_owned()));
        assert_eq!(page.prices.answer, Some(prices("kept")));
        assert_eq!(page.prices.problem.as_deref(), Some("no network"));
    }

    #[test]
    fn another_project_starts_with_nothing() {
        let (shop, api) = ("shop".to_owned(), "api".to_owned());
        let mut page = PlansAndPrices::default();
        page.opened(Some(&shop));
        page.prices_answered(Question::WhatIsOld, Ok(prices("shop")));
        page.opened(Some(&shop));
        assert!(page.prices.answer.is_some());
        page.opened(Some(&api));
        assert!(page.is_of(Some(&api)));
        assert_eq!(page.prices.answer, None);
    }
}
