use std::sync::{LazyLock, Mutex};

static LANGUAGE: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new("en".to_string()));

pub fn set_language(language: String) {
    if let Ok(mut current) = LANGUAGE.lock() {
        *current = language;
    }
}

fn is_portuguese() -> bool {
    LANGUAGE
        .lock()
        .map(|current| current.starts_with("pt"))
        .unwrap_or(false)
}

pub fn transfer_request(name: &str) -> String {
    if is_portuguese() {
        format!("{name} quer iniciar uma transferência")
    } else {
        format!("{name} want to initiate a transfer")
    }
}

pub fn temporarily_hidden() -> &'static str {
    if is_portuguese() {
        "RQuickShare está oculto temporariamente"
    } else {
        "RQuickShare is temporarily hidden"
    }
}

pub fn accept() -> &'static str {
    if is_portuguese() {
        "Aceitar"
    } else {
        "Accept"
    }
}

pub fn reject() -> &'static str {
    if is_portuguese() {
        "Recusar"
    } else {
        "Reject"
    }
}

pub fn be_visible() -> &'static str {
    if is_portuguese() {
        "Ficar visível (1m)"
    } else {
        "Be visible (1m)"
    }
}

pub fn ignore() -> &'static str {
    if is_portuguese() {
        "Ignorar"
    } else {
        "Ignore"
    }
}
