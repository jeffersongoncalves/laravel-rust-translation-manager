use std::path::{Path, PathBuf};

use laravel::config::Env;
use laravel::testing::prelude::*;
use laravel_rust_translation_manager::{
    TranslationLine, TranslationManagerServiceProvider, export, get, locales, scan, trans,
};

/// A fresh `lang` directory under `target/` for one test.
fn lang(name: &str) -> PathBuf {
    let root = PathBuf::from("target/tm-tests").join(name);
    let _ = std::fs::remove_dir_all(&root);
    let lang = root.join("lang");
    let files = [
        ("en.json", r#"{"Welcome back": "Welcome back, :name"}"#),
        (
            "pt_BR.json",
            r#"{"Welcome back": "Bem-vindo de volta, :name"}"#,
        ),
        (
            "en/auth.json",
            r#"{"failed": "These credentials do not match.", "throttle": {"wait": "Wait :seconds seconds"}}"#,
        ),
        ("pt_BR/auth.json", r#"{"failed": "Credenciais inválidas."}"#),
        (
            "vendor/billing/pt_BR/invoices.json",
            r#"{"title": "Fatura (vendor)"}"#,
        ),
    ];
    for (path, json) in files {
        let path = lang.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, json).unwrap();
    }
    let package = root.join("billing/en");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("invoices.json"), r#"{"title": "Invoice"}"#).unwrap();
    lang
}

fn app(lang: &Path) -> Application {
    let lang = lang.to_string_lossy().into_owned();
    let billing = Path::new(&lang).parent().unwrap().join("billing");
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing".to_owned()),
            ("DB_CONNECTION", "primary".to_owned()),
            ("DATABASE_URL", "sqlite::memory:".to_owned()),
            ("TRANSLATION_MANAGER_LANG_PATH", lang),
        ]))
        .with_providers(move |providers| {
            providers.add(
                TranslationManagerServiceProvider::new().namespace("billing", billing.clone()),
            );
        })
        .refresh_database()
        .create()
}

#[tokio::test]
async fn reads_files_with_fallback_namespaces_and_placeholders() -> laravel::Result<()> {
    let lang = lang("read");
    let app = app(&lang);
    app.scope(async || {
        assert_eq!(locales(), ["en", "pt_BR"]);
        assert_eq!(
            trans("pt_BR", "Welcome back", &[("name", "Ana")]).await?,
            "Bem-vindo de volta, Ana"
        );
        assert_eq!(
            get("pt_BR", "auth.failed").await?.as_deref(),
            Some("Credenciais inválidas.")
        );
        assert_eq!(
            trans("pt_BR", "auth.throttle.wait", &[("seconds", "5")]).await?,
            "Wait 5 seconds",
            "falls back to en"
        );
        assert_eq!(
            get("en", "billing::invoices.title").await?.as_deref(),
            Some("Invoice")
        );
        assert_eq!(
            get("pt_BR", "billing::invoices.title").await?.as_deref(),
            Some("Fatura (vendor)")
        );
        assert_eq!(trans("en", "nope.missing", &[]).await?, "nope.missing");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn scan_overrides_and_export() -> laravel::Result<()> {
    let lang = lang("scan");
    let app = app(&lang);
    app.scope(async || {
        assert_eq!(scan().await?, 4);
        assert_eq!(scan().await?, 4, "a rescan updates in place");
        assert_eq!(TranslationLine::query().count().await?, 4);

        let mut failed = TranslationLine::query()
            .filter(TranslationLine::group.eq("auth") & TranslationLine::key.eq("failed"))
            .first()
            .await?
            .expect("scanned");
        assert_eq!(failed.full_key(), "auth.failed");
        assert_eq!(failed.value("pt_BR"), Some("Credenciais inválidas."));

        // Read once (cached), then override: the override wins right away.
        assert_eq!(
            get("pt_BR", "auth.failed").await?.as_deref(),
            Some("Credenciais inválidas.")
        );
        failed
            .set_text("pt_BR", "Login ou senha incorretos.")
            .await?;
        assert_eq!(
            get("pt_BR", "auth.failed").await?.as_deref(),
            Some("Login ou senha incorretos.")
        );

        // A blank override is no override.
        failed.set_text("en", "  ").await?;
        assert_eq!(failed.text.as_ref().map(|t| t.0.len()), Some(1));

        let missing = TranslationLine::missing("pt_BR").await?;
        assert_eq!(
            missing
                .iter()
                .map(TranslationLine::full_key)
                .collect::<Vec<_>>(),
            ["auth.throttle.wait"]
        );

        let files = export(&[], true).await?;
        assert_eq!(files, [lang.join("pt_BR").join("auth.json")]);
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap();
        assert_eq!(written["failed"], "Login ou senha incorretos.");
        assert_eq!(
            TranslationLine::query()
                .filter(TranslationLine::text.is_not_null())
                .count()
                .await?,
            0,
            "--clear removed the override"
        );
        assert_eq!(
            get("pt_BR", "auth.failed").await?.as_deref(),
            Some("Login ou senha incorretos.")
        );
        Ok(())
    })
    .await
}
