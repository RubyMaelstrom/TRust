//! HTML #the-object-element and #the-embed-element (c4aab9ee4477).
//! The element task owns fetch, event and navigation ordering. Only the
//! current response can install a raster representation. An XML MIME type,
//! including SVG, always goes through the child document loader.

use super::*;
use crate::download::{
    distinguish_text_or_binary, identify_unknown, mime_is_renderable, parse_mime,
};

fn resource_type(
    tag: &str,
    supplied: &str,
    declared: Option<&str>,
    bytes: &[u8],
) -> Option<String> {
    let declared = declared.and_then(parse_mime);
    let supplied = parse_mime(supplied);
    let essence = |mime: &String| mime.split(';').next().unwrap_or_default().to_owned();
    let attribute = declared.as_ref().map(essence);
    let metadata = supplied.as_ref().map(essence);
    let result = match metadata.as_deref() {
        // HTML's object type algorithm only lets an explicitly declared
        // non-XML image reinterpret an octet stream. It cannot turn a
        // binary response into a scriptable Document.
        Some(mime)
            if mime == "application/octet-stream"
                || (mime == "text/plain" && distinguish_text_or_binary(bytes) != "text/plain") =>
        {
            declared.filter(|_| {
                attribute
                    .as_deref()
                    .is_some_and(|ty| ty.starts_with("image/") && !crate::js::is_xml_mime_type(ty))
            })
        }
        Some(_) => supplied,
        None => declared.or_else(|| Some(identify_unknown(bytes, true).to_owned())),
    }?;
    let ty = essence(&result);
    // TRust uses its built-in document and image handlers. Never attempt
    // to run an external plugin for other types.
    if tag == "embed" && ty == "application/octet-stream" {
        return None;
    }
    (mime_is_renderable(&ty, true)
        || crate::media::container::Container::from_essence(&ty).is_some())
    .then_some(result)
}

pub(super) fn call<'s>(
    ctx: &mut Ctx<'s>,
    _this: Value<'s>,
    args: &[Value<'s>],
) -> Result<Value<'s>, Value<'s>> {
    let dom = host_dom(ctx);
    let Some(id) = host_arg_node(&dom.borrow(), args, 0) else {
        return Ok(Value::Null);
    };
    let op = host_arg_string(ctx, args, 1);
    match op.as_str() {
        "rendered" => return Ok(Value::Bool(dom.borrow().embedded_rendered(id))),
        "clear" => {
            dom.borrow_mut().set_embedded_image(id, None);
            return Ok(Value::Undefined);
        }
        "response" => {}
        _ => return Ok(Value::Null),
    }
    let supplied = host_arg_string(ctx, args, 2);
    // Keep the response buffer in the engine for ordinary documents.
    // Only a sniff or an actual image requires a host copy.
    let ty = supplied
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let bytes = if ty.is_empty()
        || ty == "text/plain"
        || ty == "application/octet-stream"
        || (ty.starts_with("image/") && !crate::js::is_xml_mime_type(&ty))
    {
        args.get(3)
            .and_then(|v| ctx.buffer_source_bytes(v, false))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mime = {
        let dom = dom.borrow();
        if !dom.embedded_rendered(id) {
            return Ok(Value::Null);
        }
        resource_type(
            dom.tag_name(id).unwrap_or(""),
            &supplied,
            dom.attr(id, "type"),
            &bytes,
        )
    };
    let Some(mime) = mime else {
        // A successful fetch with no handler goes straight to fallback.
        // Only a failed request or a broken image dispatches error.
        return Ok(ctx.string("unsupported".to_owned()));
    };
    let essence = mime.split(';').next().unwrap_or("");
    if !essence.starts_with("image/") || crate::js::is_xml_mime_type(essence) {
        return Ok(ctx.string(mime));
    }
    let source = host_arg_usv(ctx, args, 4);
    let Some(size) = crate::img::raster_natural_size(&bytes) else {
        return Ok(Value::Null);
    };
    let calling = ctx.host_job_context();
    let state = ctx.host_mut::<HostState>().expect("embedded content owner");
    let context = node_window_context(state, &dom.borrow(), id).unwrap_or(calling);
    if let Ok(url) = url::Url::parse(&source)
        && url.scheme() != "data"
        && let Some(store) = state.network.as_ref().map(|net| net.cache.images())
    {
        // The response already passed the navigational request checks.
        // Reuse those bytes for display rather than issuing an image GET.
        let key = crate::page_images::ImageRequestKey {
            document: dom
                .borrow()
                .owner_document(id)
                .unwrap_or_else(|| dom.borrow().document()),
            url: source.clone(),
            cors: None,
            origin: realm_origin(state, context),
            cookie_restricted: dom.borrow().resource_cookies_restricted(id),
        };
        store.embedded(
            key,
            context,
            Arc::new(crate::page_images::FetchedImage::new(
                200,
                Arc::from(bytes),
                vec![url],
                None,
            )),
        );
    }
    state.service_workers.navigation_documents.remove(&id);
    state.images.borrow_mut().insert(source.clone(), size);
    dom.borrow_mut()
        .set_embedded_image(id, Some((source, size)));
    Ok(ctx.string("image".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_resource_type_preserves_document_metadata_and_limits_binary_reinterpretation() {
        let ty = |mime, declared, data| resource_type("object", mime, Some(declared), data);
        assert_eq!(
            ty("text/html; charset=utf-8", "image/png", b"text").as_deref(),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            ty("text/plain", "image/png", b"\0binary").as_deref(),
            Some("image/png")
        );
        assert_eq!(
            ty("text/plain", "image/png", b"plain").as_deref(),
            Some("text/plain")
        );
        assert_eq!(
            ty("application/octet-stream", "image/svg+xml", b"xml"),
            None
        );
        assert_eq!(ty("application/octet-stream", "text/html", b"markup"), None);
        assert_eq!(
            ty("", "image/svg+xml", b"").as_deref(),
            Some("image/svg+xml")
        );
        assert_eq!(ty("application/x-missing", "text/html", b""), None);
    }
}
