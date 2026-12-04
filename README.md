![Laravel Rust Translation Manager](banners/laravel-rust-translation-manager.png)

# Laravel Rust Translation Manager

[![Release](https://img.shields.io/github/v/release/jeffersongoncalves/laravel-rust-translation-manager?style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-translation-manager/releases)
[![Tests](https://img.shields.io/github/actions/workflow/status/jeffersongoncalves/laravel-rust-translation-manager/tests.yml?branch=main&label=tests&style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-translation-manager/actions/workflows/tests.yml)
[![License](https://img.shields.io/github/license/jeffersongoncalves/laravel-rust-translation-manager?style=flat-square)](LICENSE.md)

Database translation overrides on top of JSON lang files for [Laravel for Rust](https://laravel.com/rust). Your lang files stay the source of truth. Any line can be overridden from the database, for example from an admin screen, without a deploy. When you want the overrides in the repo, export them back into the files.

Rust port of [jeffersongoncalves/laravel-translation-manager](https://github.com/jeffersongoncalves/laravel-translation-manager).

> Laravel for Rust is in beta (0.x). This crate follows it and may break with it until 1.0.

## How it differs from the PHP package

Laravel for Rust has no translator, so the PHP package's approach of wrapping the translation loader has nothing to hook into. This crate is the translator itself:

- **Lang files are JSON.** Group files are `lang/<locale>/<group>.json` with nested objects, instead of PHP arrays.
- **Lookups are async.** `get` and `trans` are async functions, because an override can come from the database.
- **Package namespaces are registered on the provider.** Register one with `.namespace(name, path)` on the provider. A `lang/vendor/<namespace>/` directory also counts as a namespace.

## Installation

```toml
[dependencies]
laravel-rust-translation-manager = { git = "https://github.com/jeffersongoncalves/laravel-rust-translation-manager" }
```

The crate enables `laravel-rust`'s `database` feature. Your app picks the driver (`database-sqlite`, `database-mysql` or `database-postgres`).

```rust
use laravel_rust_translation_manager::TranslationManagerServiceProvider;

Application::configure()
    .with_providers(|providers| {
        providers.add(TranslationManagerServiceProvider::new().namespace("billing", "vendor/billing/lang"));
    })
```

The provider registers:

- **The `translation_lines` migration**: it runs with `cargo run -- migrate`.
- **`translation-manager:scan`**: reads every lang file into the table.
- **`translation-manager:export [--locale=pt_BR ...] [--clear]`**: writes the overrides into the lang files. `--clear` then removes them from the table.

## Configuration

| Env | Default | Meaning |
|---|---|---|
| `TRANSLATION_MANAGER_LANG_PATH` | `lang` | Where the lang files live |
| `TRANSLATION_MANAGER_LOCALES` | found in `lang/` | Comma-separated list of locales |
| `APP_FALLBACK_LOCALE` | `en` | Used when the asked locale has no line |
| `TRANSLATION_MANAGER_CACHE_STORE` | default store | Cache store for the overrides |

## Lang files

```
lang/
  en.json                         "Welcome back": "Welcome back, :name"
  pt_BR.json
  en/auth.json                    {"failed": "...", "throttle": {"wait": "Wait :seconds seconds"}}
  vendor/billing/pt_BR/invoices.json   overrides the billing package's own file
```

## Usage

```rust
use laravel_rust_translation_manager::{get, trans};

trans("pt_BR", "Welcome back", &[("name", "Ana")]).await?; // "Bem-vindo de volta, Ana"
trans("pt_BR", "auth.throttle.wait", &[("seconds", "5")]).await?; // falls back to en
get("en", "billing::invoices.title").await?; // Some("Invoice")
trans("en", "nope.missing", &[]).await?; // "nope.missing"
```

Lookup order:

1. The JSON key, then `group.key`.
2. For each one, the database override wins over the file.
3. The fallback locale is tried after the asked locale.

### Overrides

`TranslationLine` is a normal model, with one row per key:

- `source`: the file values, `locale => value`.
- `text`: the overrides.

```rust
use laravel_rust_translation_manager::TranslationLine;

let mut line = TranslationLine::query()
    .filter(TranslationLine::group.eq("auth") & TranslationLine::key.eq("failed"))
    .first()
    .await?
    .expect("run translation-manager:scan first");

line.set_text("pt_BR", "Login ou senha incorretos.").await?; // a blank value removes it
line.value("pt_BR"); // the override, else the file value
line.full_key(); // "auth.failed"

TranslationLine::missing("pt_BR").await?; // lines without any pt_BR value
```

Each group's overrides are cached until a line of the group changes. Lang files are read once per process, so restart after editing them by hand. `export` refreshes the files it writes.

## Testing

```bash
cargo test
```

The tests use `refresh_database` with SQLite. On Windows, sqlx can't rebuild the per-test database URL from a drive-letter path. Run the tests in CI or in Linux/WSL instead.

## License

The MIT License (MIT). See [LICENSE](LICENSE.md).
