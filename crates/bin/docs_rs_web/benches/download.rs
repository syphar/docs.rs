//! Full requests against a real HTTP server on localhost, read by an HTTP client:
//! * a big rustdoc zip download: raw from storage, with `Content-Length`.
//! * a typically sized rustdoc static asset: decompressed while streaming, so no length,
//!   and chunked encoding.
//! * a rustdoc HTML page: read from the rustdoc archive, decompressed and run through the
//!   HTML rewriter, chunked encoding.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use docs_rs_storage::rustdoc_archive_path;
use docs_rs_types::testing::{BAR, FOO, V1};
use docs_rs_web::{Config, RUSTDOC_STATIC_STORAGE_PREFIX, bench::web_app};
use std::time::Duration;
use tokio::{net::TcpListener, runtime};

type TestEnvironment = docs_rs_context::testing::TestEnvironment<Config>;

const ARCHIVE_SIZE: usize = 128 * 1024 * 1024;
const STATIC_ASSET_SIZE: usize = 512 * 1024;
const RUSTDOC_HTML_SIZE: usize = 512 * 1024;

/// text with a realistic compression ratio, a byte pattern would make zstd unrealistically fast.
fn content(size: usize) -> Vec<u8> {
    include_bytes!("../../../../Cargo.lock")
        .iter()
        .copied()
        .cycle()
        .take(size)
        .collect()
}

/// a rustdoc-like page, so the rewriter has a realistic amount of tags to go through.
fn rustdoc_html(size: usize) -> Vec<u8> {
    let mut html = String::from(
        r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8">
<link rel="stylesheet" href="/-/rustdoc.static/normalize-76eba96aa4d2e634.css">
<link rel="stylesheet" href="/-/rustdoc.static/rustdoc-eabf764633b9d7be.css" id="mainThemeStyle">
<title>Bar in bar - Rust</title></head><body class="rustdoc struct"><main><div class="width-limiter">"#,
    );
    for i in 0.. {
        if html.len() >= size {
            break;
        }
        html.push_str(&format!(
            r##"<section id="method.method_{i}" class="method"><a class="src rightside" href="../src/bar/lib.rs.html#{i}">source</a><h4 class="code-header">pub fn <a href="#method.method_{i}" class="fn">method_{i}</a>(&amp;self, value: <a class="struct" href="struct.Bar.html">Bar</a>) -&gt; <a class="enum" href="https://doc.rust-lang.org/nightly/core/option/enum.Option.html">Option</a>&lt;usize&gt;</h4></section><div class="docblock"><p>Returns the <code>value</code> for the given index, or <code>None</code> if the index is out of bounds.</p></div>"##
        ));
    }
    html.push_str("</div></main></body></html>");
    html.into_bytes()
}

/// returns the size of the response body.
async fn download(client: &reqwest::Client, url: &str) -> usize {
    let mut response = client.get(url).send().await.unwrap();
    assert!(response.status().is_success(), "{}", response.status());

    let mut size = 0;
    while let Some(chunk) = response.chunk().await.unwrap() {
        size += chunk.len();
    }
    size
}

fn download_bench(c: &mut Criterion) {
    // silence logs, the test environment keeps an already set subscriber
    tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default()).unwrap();

    let runtime = runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    let (_env, base_url) = runtime.block_on(async {
        let env = TestEnvironment::new().await.unwrap();
        env.fake_release()
            .await
            .name(FOO)
            .version(V1)
            .create()
            .await
            .unwrap();

        env.fake_release()
            .await
            .name(BAR)
            .version(V1)
            .rustdoc_file_with("big/index.html", &rustdoc_html(RUSTDOC_HTML_SIZE))
            .create()
            .await
            .unwrap();

        let storage = env.context().storage().unwrap();
        // replace the generated archive with a big one; the download handler streams it raw.
        storage
            .store_one_uncompressed(rustdoc_archive_path(&FOO, &V1), content(ARCHIVE_SIZE))
            .await
            .unwrap();
        // stored compressed, so it's served decompressed, without a known length.
        storage
            .store_one(
                format!("{RUSTDOC_STATIC_STORAGE_PREFIX}asset.js"),
                content(STATIC_ASSET_SIZE),
            )
            .await
            .unwrap();

        let app = web_app(env.config().clone(), env.context().clone())
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // without `TCP_NODELAY`, responses written in several small writes (like rewritten
        // rustdoc HTML) wait ~40ms for the client's delayed ACK (Nagle's algorithm).
        let listener = axum::serve::ListenerExt::tap_io(listener, |tcp| {
            let _ = tcp.set_nodelay(true);
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        (env, format!("http://{addr}"))
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let cases = [
        (
            "zip_content_length",
            format!("{base_url}/crate/{FOO}/{V1}/download"),
            ARCHIVE_SIZE,
        ),
        (
            "static_chunked",
            format!("{base_url}/-/rustdoc.static/asset.js"),
            STATIC_ASSET_SIZE,
        ),
        (
            "rustdoc_html",
            format!("{base_url}/{BAR}/{V1}/big/"),
            RUSTDOC_HTML_SIZE,
        ),
    ];

    let mut group = c.benchmark_group("download");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(15));
    for (name, url, size) in &cases {
        // `>=`, because the rewriter adds our topbar & assets to rustdoc HTML.
        assert!(runtime.block_on(download(&client, url)) >= *size, "{name}");

        group.throughput(Throughput::Bytes(*size as u64));
        group.bench_function(*name, |b| {
            b.to_async(&runtime).iter(|| download(&client, url));
        });
    }
    group.finish();
}

criterion_group!(benches, download_bench);
criterion_main!(benches);
