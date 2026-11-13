//! Роутер: переключение между экранами приложения (плеер, настройки).
//!
//! Пока — минимальный каркас; связывание с UI появится вместе с навигацией.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Player,
    Settings,
}

#[derive(Debug)]
pub struct Router {
    route: Route,
}

impl Router {
    pub fn new() -> Self {
        Self { route: Route::Player }
    }

    pub fn route(&self) -> Route {
        self.route
    }

    pub fn navigate(&mut self, route: Route) {
        self.route = route;
    }
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}
