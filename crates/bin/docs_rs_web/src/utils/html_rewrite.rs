use crate::{
    handlers::rustdoc::RustdocPage,
    metrics::WebMetrics,
    page::{
        TemplateData,
        templates::{Body, Head, Vendored},
    },
};
use anyhow::{Context as _, anyhow};
use askama::Template;
use async_stream::stream;
use axum::body::Bytes;
use bytes::BytesMut;
use docs_rs_types::ByteSize;
use futures_util::{Stream, StreamExt as _};
use lol_html::{element, errors::RewritingError};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};
use tokio::{io::AsyncRead, task::JoinHandle};
use tokio_util::io::ReaderStream;
use tracing::{Span, error, instrument};
use tracing_futures::Instrument as _;

const CHANNEL_SIZE: usize = 64;
/// lol_html emits many tiny fragments; coalesce them so we don't send one frame per fragment.
const OUTPUT_BUFFER_SIZE: usize = 16 * 1024;

#[derive(thiserror::Error, Debug)]
pub(crate) enum RustdocRewritingError {
    #[error("HTML rewriter error: {0}")]
    RewritingError(#[from] lol_html::errors::RewritingError),
    #[error("generic error while rewriting rustdoc HTML: {0}")]
    Other(#[from] anyhow::Error),
}

/// Rewrite a rustdoc page to have the docs.rs topbar
///
/// Given a rustdoc HTML page and a context to serialize it with,
/// render the `rustdoc/` templates with the `html`.
/// The output is an HTML page which has not yet been UTF-8 validated.
/// In practice, the output should always be valid UTF-8.
#[instrument(skip_all, fields(memory_limit = max_allowed_memory_usage.as_u64()))]
pub(crate) fn rewrite_rustdoc_html_stream<R>(
    template_data: Arc<TemplateData>,
    mut reader: R,
    max_allowed_memory_usage: ByteSize,
    data: Arc<RustdocPage>,
    otel_metrics: Arc<WebMetrics>,
) -> impl Stream<Item = Result<Bytes, RustdocRewritingError>> + Send + 'static
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let stream_span = Span::current();

    stream!({
        let (input_sender, mut input_receiver) =
            tokio::sync::mpsc::channel::<Option<Bytes>>(CHANNEL_SIZE);
        let (result_sender, mut result_receiver) =
            tokio::sync::mpsc::channel::<Bytes>(CHANNEL_SIZE);

        let producer_span = tracing::info_span!("producer_task");

        let join_handle: JoinHandle<anyhow::Result<_>> = tokio::spawn(
            async move {
                // we're using the rendering threadpool to limit CPU usage on the server, and to
                // offload potentially CPU intensive stuff from the tokio runtime.
                // Also this lets us limit the threadpool size and through that the CPU usage.
                let render_span = tracing::info_span!("render_task");
                template_data
                    .render_in_threadpool(move || {
                        use lol_html::html_content::{ContentType, Element};
                        use lol_html::{HtmlRewriter, MemorySettings, Settings};

                        let head_html = Head::new(&data).render().unwrap();
                        let vendored_html = Vendored.render().unwrap();
                        let body_html = Body.render().unwrap();
                        let topbar_html = data.render().unwrap();

                        // Everything we change is in front of the rustdoc body content, apart from
                        // the closing `</body>`. So after the `<body>` start tag we stop feeding
                        // lol_html (its selector matching costs on every tag) and pass the rest
                        // through, with `BodyEndRewriter` handling the closing tag.
                        let body_seen = Cell::new(false);
                        // lol_html closed the body itself (`<body>` and `</body>` were in the same chunk).
                        let body_closed = Rc::new(Cell::new(false));

                        // Before: <body> ... rustdoc content ... </body>
                        // After:
                        // ```html
                        // <div id="rustdoc_body_wrapper" class="{{ rustdoc_body_class }}" tabindex="-1">
                        //      ... rustdoc content ...
                        // </div>
                        // ```
                        let body_handler = |rustdoc_body_class: &mut Element| {
                            // Add the `rustdoc` classes to the html body
                            let mut tmp;
                            let klass =
                                if let Some(classes) = rustdoc_body_class.get_attribute("class") {
                                    tmp = classes;
                                    tmp.push_str(" container-rustdoc");
                                    &tmp
                                } else {
                                    "container-rustdoc"
                                };
                            rustdoc_body_class.set_attribute("class", klass)?;
                            rustdoc_body_class.set_attribute("id", "rustdoc_body_wrapper")?;
                            rustdoc_body_class.set_attribute("tabindex", "-1")?;
                            // Change the `body` to a `div`
                            rustdoc_body_class.set_tag_name("div")?;
                            // Prepend the askama content
                            rustdoc_body_class.prepend(&body_html, ContentType::Html);
                            // Wrap the transformed body and topbar into a <body> element
                            rustdoc_body_class
                                .before(r#"<body class="rustdoc-page">"#, ContentType::Html);
                            // Insert the topbar outside of the rustdoc div
                            rustdoc_body_class.before(&topbar_html, ContentType::Html);
                            // Finalize body with </body>
                            rustdoc_body_class.after("</body>", ContentType::Html);
                            if let Some(handlers) = rustdoc_body_class.end_tag_handlers() {
                                let body_closed = body_closed.clone();
                                handlers.push(Box::new(move |_| {
                                    body_closed.set(true);
                                    Ok(())
                                }));
                            }
                            body_seen.set(true);

                            Ok(())
                        };

                        let settings = Settings::new()
                            .append_element_content_handler(
                                // Append `style.css` stylesheet after all head elements.
                                element!("head", |head: &mut Element| {
                                    head.append(&head_html, ContentType::Html);
                                    Ok(())
                                }),
                            )
                            .append_element_content_handler(element!("body", body_handler))
                            .append_element_content_handler(
                                // Append `vendored.css` before `rustdoc.css`, so that the duplicate copy of
                                // `normalize.css` will be overridden by the later version.
                                //
                                // Later rustdoc has `#mainThemeStyle` that could be used, but pre-2018 docs
                                // don't have this:
                                //
                                // https://github.com/rust-lang/rust/commit/003b2bc1c65251ec2fc80b78ed91c43fb35402ec
                                //
                                // Pre-2018 rustdoc also didn't have the resource suffix, but docs.rs was using a fork
                                // that had implemented it already then, so we can assume the css files are
                                // `<some path>/rustdoc-<some suffix>.css` and use the `-` to distinguish from the
                                // `rustdoc.static` path.
                                element!(
                                    "link[rel='stylesheet'][href*='rustdoc-']",
                                    move |rustdoc_css: &mut Element| {
                                        rustdoc_css.before(&vendored_html, ContentType::Html);
                                        Ok(())
                                    }
                                ),
                            )
                            .with_memory_settings(
                                MemorySettings::new().with_max_allowed_memory_usage(
                                    max_allowed_memory_usage.as_u64() as usize,
                                ),
                            );

                        // shared between the rewriter's output sink and the loop below,
                        // which flushes after each input chunk so we never hold output back
                        // while waiting for more input.
                        let output_buffer =
                            RefCell::new(BytesMut::with_capacity(OUTPUT_BUFFER_SIZE));
                        let flush = || {
                            let mut buffer = output_buffer.borrow_mut();
                            if !buffer.is_empty() {
                                // this can fail only when the receiver is dropped, in which case
                                // we exit this thread anyways.
                                let _ = result_sender.blocking_send(buffer.split().freeze());
                            }
                        };
                        let body_end = RefCell::new(BodyEndRewriter::default());
                        let write_output = |chunk: &[u8]| {
                            let full = {
                                let mut buffer = output_buffer.borrow_mut();
                                if body_seen.get() {
                                    body_end.borrow_mut().write(chunk, &mut buffer);
                                } else {
                                    buffer.extend_from_slice(chunk);
                                }
                                buffer.len() >= OUTPUT_BUFFER_SIZE
                            };
                            if full {
                                flush();
                            }
                        };
                        let mut rewriter = Some(HtmlRewriter::new(settings, |chunk: &[u8]| {
                            write_output(chunk)
                        }));
                        while let Some(chunk) = input_receiver
                            .blocking_recv()
                            .ok_or_else(|| anyhow!("couldn't receive from input_receiver"))?
                        {
                            // receive data from the input receiver.
                            // `input_receiver` is a non-async one.
                            // Since we're in a normal background thread, we can use the blocking `.recv`
                            // here.
                            // We will get `None` when the reader is done reading,
                            // so that's our signal to exit this loop and finalize below.
                            if let Some(r) = &mut rewriter {
                                r.write(&chunk)?;
                                if body_seen.get() {
                                    // flushes the input lol_html still buffers (e.g. a partial tag)
                                    rewriter.take().expect("checked above").end()?;
                                }
                            } else {
                                write_output(&chunk);
                            }
                            flush();
                        }
                        // finalize everything. Will trigger the output sink (and through that,
                        // sending data to the `result_sender`).
                        if let Some(rewriter) = rewriter {
                            rewriter.end()?;
                        }
                        body_end
                            .into_inner()
                            .finish(!body_closed.get(), &mut output_buffer.borrow_mut());
                        flush();
                        Ok(())
                    })
                    .instrument(render_span)
                    .await?;
                Ok(())
            }
            .instrument(producer_span),
        );

        let mut reader_stream = ReaderStream::new(&mut reader);
        while let Some(chunk) = reader_stream.next().await {
            let chunk = chunk.map_err(|err| {
                error!(?err, "error while reading from rustdoc HTML reader");
                RustdocRewritingError::Other(err.into())
            })?;

            if let Err(err) = input_sender.send(Some(chunk)).await {
                error!(
                    ?err,
                    "error when trying to send chunk to html rewriter thread"
                );
                yield Err(RustdocRewritingError::Other(err.into()));
                break;
            }

            while let Ok(bytes) = result_receiver.try_recv() {
                yield Ok(bytes);
            }
        }
        // This signals the renderer thread to finalize & exit.
        if let Err(err) = input_sender.send(None).await {
            error!(
                ?err,
                "error when trying to send end signal to html rewriter thread"
            );
            yield Err(RustdocRewritingError::Other(err.into()));
        }
        while let Some(bytes) = result_receiver.recv().await {
            yield Ok(bytes);
        }

        join_handle
            .await
            .context("task join failed")?
            .map_err(|e| {
                error!(?e, "error while rewriting rustdoc HTML");
                // our `render_in_threadpool` and so the async tokio task return an `anyhow::Result`.
                // In most cases this will be an error from the `HtmlRewriter`, which we'll get as a
                // `RewritingError` which we extract here again. The other cases remain an
                // `anyhow::Error`.
                match e.downcast::<RewritingError>() {
                    Ok(e) => {
                        if matches!(e, RewritingError::MemoryLimitExceeded(_)) {
                            otel_metrics.html_rewrite_ooms.add(1, &[]);
                        }
                        RustdocRewritingError::RewritingError(e)
                    }
                    Err(e) => RustdocRewritingError::Other(e),
                }
            })?;
    })
    .instrument(stream_span)
}

const BODY_END: &[u8] = b"</body>";

/// Streams the page after the `<body>` start tag through, holding back the bytes from the
/// last (ASCII case-insensitive) `</body>`, so it can be prefixed with `</div>` at the end.
#[derive(Default)]
struct BodyEndRewriter {
    held: Vec<u8>,
}

impl BodyEndRewriter {
    fn write(&mut self, chunk: &[u8], out: &mut BytesMut) {
        // shortcut: everything after the last `</body>` is held, which is unbounded for
        // pages with lots of content after it. Rustdoc only has `</html>` there.
        if self.held.is_empty() {
            let hold_from = hold_from(chunk);
            out.extend_from_slice(&chunk[..hold_from]);
            self.held.extend_from_slice(&chunk[hold_from..]);
        } else {
            self.held.extend_from_slice(chunk);
            let hold_from = hold_from(&self.held);
            out.extend_from_slice(&self.held[..hold_from]);
            self.held.drain(..hold_from);
        }
    }

    fn finish(self, close_div: bool, out: &mut BytesMut) {
        if close_div && starts_with_ignore_ascii_case(&self.held, BODY_END) {
            out.extend_from_slice(b"</div>");
        }
        out.extend_from_slice(&self.held);
    }
}

/// Start of the last `</body>`, or else of a `</body>` prefix at the end that might continue
/// in the next chunk; `buf.len()` if there is neither.
fn hold_from(buf: &[u8]) -> usize {
    memchr::memrchr_iter(b'<', buf)
        .find(|&i| starts_with_ignore_ascii_case(&buf[i..], BODY_END))
        .or_else(|| {
            let i = memchr::memrchr(b'<', buf)?;
            let rest = &buf[i..];
            (rest.len() < BODY_END.len() && rest.eq_ignore_ascii_case(&BODY_END[..rest.len()]))
                .then_some(i)
        })
        .unwrap_or(buf.len())
}

fn starts_with_ignore_ascii_case(buf: &[u8], prefix: &[u8]) -> bool {
    buf.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

#[cfg(test)]
mod test {
    use super::{BodyEndRewriter, BytesMut};
    use crate::testing::{
        AxumResponseTestExt, AxumRouterTestExt, TestEnvironmentExt as _, async_wrapper,
    };
    use docs_rs_types::testing::V1;

    #[test]
    fn rewriting_only_injects_css_once() {
        async_wrapper(|env| async move {
            env.fake_release().await
                .name("testing")
                .version(V1)
                // A somewhat representative rustdoc html file from 2016
                .rustdoc_file_with("2016/index.html", br#"
                    <html>
                        <head>
                            <meta charset="utf-8">
                            <link rel="stylesheet" type="text/css" href="../../../rustdoc-20160728-1.12.0-nightly-54c0dcfd6.css">
                            <link rel="stylesheet" type="text/css" href="../../../main-20160728-1.12.0-nightly-54c0dcfd6.css">
                        </head>
                    </html>
                "#)
                // A somewhat representative rustdoc html file from late 2022
                .rustdoc_file_with("2022/index.html", br#"
                    <html>
                        <head>
                            <meta charset="utf-8">
                            <link rel="preload" as="font" type="font/woff2" crossorigin="" href="/-/rustdoc.static/SourceSerif4-Regular-1f7d512b176f0f72.ttf.woff2">
                            <link rel="stylesheet" href="/-/rustdoc.static/normalize-76eba96aa4d2e634.css">
                            <link rel="stylesheet" href="/-/rustdoc.static/rustdoc-eabf764633b9d7be.css" id="mainThemeStyle">
                            <link rel="stylesheet" disabled="" href="/-/rustdoc.static/dark-e2f4109f2e82e3af.css">
                            <script src="/-/rustdoc.static/storage-d43fa987303ecbbb.js"></script>
                            <noscript><link rel="stylesheet" href="/-/rustdoc.static/noscript-13285aec31fa243e.css"></noscript>
                        </head>
                    </html>
                "#)
                .create().await?;

            let web = env.web_app().await;
            let output = web
                .get(&format!("/testing/{V1}/2016/"))
                .await?
                .text()
                .await?;
            let vendored_css = format!(
                r#"href="/-/static/v/{}/vendored.css""#,
                crate::STATIC_ASSET_HASH,
            );
            assert_eq!(output.matches(&vendored_css).count(), 1);

            let output = web
                .get(&format!("/testing/{V1}/2022/"))
                .await?
                .text()
                .await?;
            assert_eq!(output.matches(&vendored_css).count(), 1);

            Ok(())
        });
    }

    #[test]
    fn rewriting_large_page_keeps_all_content() {
        async_wrapper(|env| async move {
            // bigger than `OUTPUT_BUFFER_SIZE`, so we flush multiple times
            let body: String = (0..5_000).map(|i| format!("<p>line {i}</p>")).collect();
            env.fake_release()
                .await
                .name("testing")
                .version(V1)
                .rustdoc_file_with(
                    "big/index.html",
                    format!("<html><head></head><body>{body}<p>the end</p></body></html>")
                        .as_bytes(),
                )
                .create()
                .await?;

            let output = env
                .web_app()
                .await
                .get(&format!("/testing/{V1}/big/"))
                .await?
                .text()
                .await?;

            assert!(output.contains("<p>line 0</p>"));
            assert!(output.contains("<p>line 4999</p><p>the end</p></div></body></html>"));
            assert_eq!(output.matches("</body>").count(), 1);
            Ok(())
        });
    }

    #[test]
    fn rewriting_small_page_closes_body_once() {
        async_wrapper(|env| async move {
            env.fake_release()
                .await
                .name("testing")
                .version(V1)
                .rustdoc_file_with(
                    "small/index.html",
                    b"<html><head></head><body><p>the end</p></body></html>",
                )
                .create()
                .await?;

            let output = env
                .web_app()
                .await
                .get(&format!("/testing/{V1}/small/"))
                .await?
                .text()
                .await?;

            assert!(output.contains("<p>the end</p></div></body></html>"));
            assert_eq!(output.matches("</body>").count(), 1);
            Ok(())
        });
    }

    #[test]
    fn body_end_rewriter() {
        fn rewrite(input: &[u8], chunk_size: usize, close_div: bool) -> String {
            let mut rewriter = BodyEndRewriter::default();
            let mut out = BytesMut::new();
            for chunk in input.chunks(chunk_size) {
                rewriter.write(chunk, &mut out);
            }
            rewriter.finish(close_div, &mut out);
            String::from_utf8(out.to_vec()).unwrap()
        }

        for (input, expected) in [
            ("<p>a</p></body></html>", "<p>a</p></div></body></html>"),
            ("<p>a</p></BODY></html>", "<p>a</p></div></BODY></html>"),
            ("a</body>b</body>c", "a</body>b</div></body>c"),
            ("<p>a</p></bod", "<p>a</p></bod"),
            ("<p>a</p>", "<p>a</p>"),
            ("", ""),
        ] {
            for chunk_size in 1..=input.len().max(1) {
                assert_eq!(rewrite(input.as_bytes(), chunk_size, true), expected);
                assert_eq!(rewrite(input.as_bytes(), chunk_size, false), input);
            }
        }
    }
}
