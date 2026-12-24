# bea-rs

Read US regional income and GDP, plus the successive estimates of national GDP since 2002, from the Bureau of Economic Analysis in Rust.

![A value decoded from an invented response](docs/showcase/showcase.png)

*Real output on invented sample data; more in [docs/showcase.md](docs/showcase.md).*

`bea-rs` gives Rust applications a reusable blocking client for BEA Regional API data and national GDP/GDI vintages.

## Install

```toml
[dependencies]
bea = { git = "https://github.com/davidawad/bea-rs", tag = "v0.1.0" }
```

## Usage

Set `BEA_API_KEY`, or pass a key directly with `Client::new`. An optional cache directory is supplied by the caller; the client keeps no global cache state.

```rust,no_run
use bea::{Client, Result};

fn main() -> Result<()> {
    let client = Client::from_env()?.with_cache_dir("./bea-cache");
    let observation = client.get_data("CAINC1", "3", "00000", "LAST5")?;
    println!("{}: {}", observation.year, observation.value);
    Ok(())
}
```

The same example is available at [`examples/basic.rs`](examples/basic.rs) and is built by the crate's example target.

National GDP/GDI vintages use the public, keyless workbook without writing or caching the archive:

```rust,no_run
use bea::{Client, Result};

fn main() -> Result<()> {
    let rows = Client::keyless()?.get_gdp_vintage_history()?;
    for row in rows.iter().filter(|row| row.quarter == "2026Q2" && row.statistic == "gdp") {
        println!("{} {} {} {:?}", row.quarter, row.vintage, row.value, row.release_date);
    }
    Ok(())
}
```

## Authentication and coverage

The Regional API reads `BEA_API_KEY` with `Client::from_env`, or accepts a credential directly through `Client::new`. It never includes the key in `Observation::source_url`. The national GDP/GDI workbook is keyless and bounded to a 2 MB response; it is parsed in memory and discarded. The parser preserves the reported quarter, estimate label, statistic, header unit, and explicit release date. An unparseable or absent release date remains unknown. `revision_from_initial` computes a later estimate minus the initial estimate in the same source units (GDP: Advance; GDI: Second).

The workbook distinguishes billions of current dollars from percent change from the preceding period. Growth rates are not dollar levels. The workbook is a publication archive, not a promise of complete revision history; it begins in 2002, and some GDI estimates or later releases are absent. There is no inferred timestamp for when an individual cell first became available.

| Terms question | Finding |
|---|---|
| Automated access allowed? | Yes. The API terms allow services to retrieve, display, and analyze BEA data. |
| Redistribution of data | The API terms do not state a general redistribution permission or prohibition. Check applicable data-specific terms before redistributing. |
| Attribution required? | Yes. Services using the API should prominently display: “This product uses the Bureau of Economic Analysis (BEA) Data API but is not endorsed or certified by BEA.” |
| Rate limits | BEA may impose access, call, or use limits and may block attempts to exceed or circumvent them; no numeric limit is stated in the terms. |

BEA states that its data are public domain unless otherwise marked ([FAQ 147](https://www.bea.gov/help/faq/147)); the [news archive](https://www.bea.gov/news/archive) is the provider's publication archive. This client requests only the linked vintage workbook and retains no bulk archive.

Source: [BEA API Terms of Service](https://apps.bea.gov/API/_pdf/bea_api_tos.pdf), read 2026-11-22. API use is permitted for retrieval and analysis, so this client may be used for its intended purpose; the terms' attribution and usage limits still apply.

## Related crates

[`bears`](https://crates.io/crates/bears) is a larger async wrapper for the whole BEA API; use it if you need the national or industry tables. This crate is a small blocking client for the Regional tables and the GDP/GDI vintage workbook. Checked on crates.io 2026-12-24.

## License

GPL-3.0-or-later; see [LICENSE](LICENSE). Unofficial client, not affiliated with or endorsed by the Bureau of Economic Analysis.
