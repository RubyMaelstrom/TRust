//! Original localhost fixtures, never third-party challenge code or values.
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn serve(body: String, extra: &'static str) -> (Url, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = body.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let mut chunk = [0; 2048];
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..n]);
                }
                let path = std::str::from_utf8(&request)
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap();
                let (mime, body) = match path {
                    "/jump-frame" => (
                        "text/html; charset=utf-8",
                        r#"<!doctype html><script>
                        onload=()=>setTimeout(()=>location.replace('/child-chosen'),0)
                    </script>"#,
                    ),
                    "/child-chosen" => (
                        "text/html; charset=utf-8",
                        r#"<!doctype html><script>
                        onload=()=>setTimeout(()=>{
                            const entry=performance.getEntriesByType('navigation')[0];
                            parent.postMessage(entry ? entry.name : 'no navigation timing','*');
                        },0);
                    </script>"#,
                    ),
                    "/missing-object" => ("text/plain; charset=utf-8", "not available"),
                    "/data" | "/xhr" => ("text/plain", "original bytes"),
                    "/child" => (
                        "text/html",
                        "<!doctype html><head><link rel='stylesheet' href='/main.css'><script src='/parser.js'></script></head><body>original child",
                    ),
                    "/parser.js" => (
                        "text/javascript",
                        "globalThis.parserTimingVisible=performance.getEntriesByName(new URL('/parser.js',location.href).href).length===1;",
                    ),
                    "/dynamic.js" => (
                        "text/javascript",
                        "globalThis.dynamicTimingVisible=performance.getEntriesByName(new URL('/dynamic.js',location.href).href).length===1;",
                    ),
                    "/module.js" => ("text/javascript", "globalThis.originalModuleLoaded=true;"),
                    "/main.css" | "/dynamic.css" | "/print.css" => {
                        ("text/css", "body { color: black }")
                    }
                    "/image.svg" => (
                        "image/svg+xml",
                        "<svg xmlns='http://www.w3.org/2000/svg' width='2' height='2'><path fill='red' d='M0 0h2v2H0z'/></svg>",
                    ),
                    "/bad-image" => ("image/png", "not an image"),
                    _ => ("text/html", body.as_str()),
                };
                let status = if path == "/missing-object" {
                    "404 Not Found"
                } else {
                    "200 OK"
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n{extra}\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });
    (url, server)
}

#[tokio::test]
async fn resource_timing_element_fetches_keep_native_measurements_and_completion_order() {
    let html = r#"<!doctype html><head>
    <link rel="stylesheet" href="/main.css"><link rel="stylesheet" media="print" href="/print.css">
    <link rel="modulepreload" href="/module.js"><script src="/parser.js"></script>
    <script type="module" src="/module.js"></script></head><body><script>
    addEventListener('load',async()=>{
      try {
        const check=(v,m)=>{if(!v)throw Error(m)};
        const entry=(path,type)=>{const rows=performance.getEntriesByName(new URL(path,location.href).href,'resource');
          check(rows.length===1,path+' entry count '+rows.length); const e=rows[0];
          check(e.initiatorType===type,path+' initiator');
          check(e.startTime>=0 && e.fetchStart>=e.startTime && e.requestStart>=e.fetchStart &&
            e.responseStart>=e.requestStart && e.responseEnd>=e.responseStart && e.responseEnd<=performance.now(),path+' timestamps');
          check(e.responseStatus===200 && e.decodedBodySize>0,path+' real response');return e;};
        check(parserTimingVisible,'parser script entry before execution');
        check(entry('/parser.js','script').transferSize>0,'parser preload retains network timing');
        check(entry('/parser.js','script').renderBlockingStatus==='blocking','parser script blocks');
        check(entry('/main.css','css').renderBlockingStatus==='blocking','head sheet blocks');
        check(entry('/print.css','css').renderBlockingStatus==='non-blocking','unmatched media does not block');
        check(entry('/module.js','script').transferSize>0,'module preload retains network timing');
        check(originalModuleLoaded,'module preload consumed');
        const observed=[];const observer=new PerformanceObserver(list=>observed.push(...list.getEntries()));
        observer.observe({type:'resource'});
        await new Promise((resolve,reject)=>{const s=document.createElement('script');s.src='/dynamic.js';
          s.onload=()=>{try{check(entry('/dynamic.js','script').renderBlockingStatus==='non-blocking','late script');check(dynamicTimingVisible,'dynamic entry before execution');resolve()}catch(e){reject(e)}};
          s.onerror=reject;document.head.appendChild(s)});
        await new Promise((resolve,reject)=>{const l=document.createElement('link');l.rel='stylesheet';l.href='/dynamic.css';
          l.onload=()=>{try{check(entry('/dynamic.css','css').renderBlockingStatus==='non-blocking','late sheet');resolve()}catch(e){reject(e)}};
          l.onerror=reject;document.head.appendChild(l)});
        for(const [path,works] of [['/image.svg',true],['/bad-image',false]]) {
          await new Promise((resolve,reject)=>{const i=new Image();
            const done=ok=>{try{check(ok===works,'image decode outcome');entry(path,'img');resolve()}catch(e){reject(e)}};
            i.onload=()=>done(true);i.onerror=()=>done(false);i.src=path});
        }
        await new Promise(resolve=>setTimeout(resolve,100));
        check(observed.length===4,'one observer record per dynamic fetch');observer.disconnect();
        document.body.setAttribute('data-resource-elements','ok');
      } catch(e) {document.body.setAttribute('data-resource-elements',String(e && e.message || e));}
    });</script>"#;
    let (url, server) = serve(String::from(html), "").await;
    let response = fetch(&Request::get(url)).await.unwrap();
    let response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    let rendered =
        super::tests::navigation_timing_snapshot_after(response, "data-resource-elements=").await;
    server.abort();
    assert!(
        rendered.contains("data-resource-elements=\"ok\""),
        "{rendered}"
    );
}

#[tokio::test]
async fn resource_timing_container_navigation_respects_tao_and_child_ownership() {
    let (cross, cross_server) = serve(String::new(), "").await;
    let (allowed, allowed_server) = serve(String::new(), "Timing-Allow-Origin: *\r\n").await;
    let html = r#"<!doctype html><body><script>
    addEventListener('load',async()=>{
      try {
        const check=(v,m)=>{if(!v)throw Error(m)};
        performance.clearResourceTimings();
        for(const [url,detail] of [[new URL('/child',location.href).href,true],['CROSSchild',false],['ALLOWEDchild',true]]) {
          const f=document.createElement('iframe');
          await new Promise((resolve,reject)=>{f.onload=()=>{try {
            const entries=performance.getEntriesByName(url,'resource');
            check(entries.length===1,'iframe entry before load '+entries.length); const e=entries[0];
            check(e.initiatorType==='iframe' && e.startTime>=0 && e.responseEnd>=e.startTime && e.responseEnd<=performance.now(),'iframe lifetime');
            if(detail) check(e.requestStart>=e.startTime && e.responseStart>=e.requestStart,'allowed detail');
            else check(e.fetchStart===0 && e.requestStart===0 && e.responseStart===0 && e.transferSize===0 &&
              e.decodedBodySize===0 && e.responseStatus===0,'opaque iframe fallback');
            if(new URL(url).origin===location.origin) {
              check(f.contentWindow.parserTimingVisible,'child parser entry before execution');
              const child=f.contentWindow.performance.getEntriesByType('resource');
              check(child.filter(e=>e.initiatorType==='script').length===1 && child.filter(e=>e.initiatorType==='css').length===1,'child owns its resources');
            }
            resolve();
          }catch(e){reject(e)}}; f.src=url;document.body.appendChild(f)});
        }
        check(performance.getEntriesByType('resource').length===3,'only navigation entries in parent');
        document.body.setAttribute('data-resource-container','ok');
      }catch(e){document.body.setAttribute('data-resource-container',String(e && e.message || e))}
    });</script>"#.replace("CROSS",cross.as_str()).replace("ALLOWED",allowed.as_str());
    let (url, server) = serve(html, "").await;
    let response = fetch(&Request::get(url)).await.unwrap();
    let response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    let rendered =
        super::tests::navigation_timing_snapshot_after(response, "data-resource-container=").await;
    server.abort();
    cross_server.abort();
    allowed_server.abort();
    assert!(
        rendered.contains("data-resource-container=\"ok\""),
        "{rendered}"
    );
}

#[tokio::test]
async fn resource_timing_child_location_never_exposes_its_url_to_the_parent() {
    // HTML #create-navigation-params-by-fetching, #iframe-load-event-steps.
    // Exercise the detailed and fallback paths. TAO cannot turn a child's
    // own Location replacement into a request by the container.
    let (remote, remote_server) = serve(String::new(), "").await;
    let (allowed, allowed_server) = serve(String::new(), "Timing-Allow-Origin: *\r\n").await;
    let html=r#"<!doctype html><body><script>
    onload=async()=>{
      try {
        for (const base of [location.origin+'/','REMOTE','ALLOWED']) {
          const frame=document.createElement('iframe');
          const done=new Promise(resolve=>onmessage=e=>{if(e.source===frame.contentWindow)resolve(e.data)});
          frame.src=base+'jump-frame';
          document.body.appendChild(frame);
          const result=await done;
          if(result!==base+'child-chosen') throw Error('child '+result);
          const entries=url=>performance.getEntriesByName(base+url,'resource');
          if(entries('jump-frame').length!==1) throw Error('missing initial entry');
          if(entries('child-chosen').length) throw Error('child location exposed');
          frame.remove();
        }
        document.body.dataset.childTiming='ok';
      } catch(e) {document.body.dataset.childTiming=e.message}
    };</script>"#.replace("REMOTE",remote.as_str()).replace("ALLOWED",allowed.as_str());
    let (url, server) = serve(html, "").await;
    let response = fetch(&Request::get(url)).await.unwrap();
    let response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    let rendered =
        super::tests::navigation_timing_snapshot_after(response, "data-child-timing=").await;
    for handle in [server, remote_server, allowed_server] {
        handle.abort();
    }
    assert!(rendered.contains("data-child-timing=\"ok\""), "{rendered}");
}

#[tokio::test]
async fn resource_timing_imports_follow_the_declaring_sheet_and_its_document() {
    // A cross-origin sheet may name a same-origin sheet, whose own imports
    // must stay private too. TAO on any of the descendants cannot opt the
    // parent into publishing them. The styles must apply in either case.
    let address = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
    let base = address.clone();
    let other = referer_server::Server::start(move |path| {
        let body = match path {
            "/opaque.css" => format!("@import '{}/back.css';", base.get().unwrap()),
            "/readable.css" => "@import '/revealed.css';".into(),
            _ => "p {width:5px}".into(),
        };
        (
            "text/css".into(),
            "Access-Control-Allow-Origin: *\r\nTiming-Allow-Origin: *\r\n".into(),
            body.into_bytes(),
        )
    })
    .await;
    let remote = other.base.clone();
    let page=referer_server::Server::start(move |path|{
        let body=match path {
            "/"=>return ("text/html".into(),String::new(),r#"<!doctype html>
                <link rel=stylesheet href=/main.css>
                <style>@import '/inline.css';</style>
                <p>content</p>
                <script>
                onload=async()=>{
                  const check=(v,m)=>{if(!v)throw Error(m)};
                  const rows=url=>performance.getEntriesByName(new URL(url,location.href).href,"resource");
                  const one=(url,status)=>{
                    const r=rows(url);
                    check(r.length===1,url+" entries "+r.length);
                    const e=r[0];
                    check(e.initiatorType==="css"&&e.responseStatus===status,url+" fields "+e.initiatorType+" "+e.responseStatus);
                    return e;
                  };
                  try {
                    one("/inline.css",200);
                    const main=one("/main.css",200);
                    const child=one("/child.css",200);
                    check(main.renderBlockingStatus===child.renderBlockingStatus,"render blocking");
                    one("REMOTE/opaque.css",0);
                    check(!rows("/back.css").length&&!rows("/private.css").length,"opaque ancestry");
                    check(getComputedStyle(document.querySelector("p")).height==="23px","opaque sheet still applies");
                    const link=document.createElement("link");
                    link.rel="stylesheet";link.crossOrigin="anonymous";link.href="REMOTE/readable.css";
                    await new Promise((resolve,reject)=>{link.onload=resolve;link.onerror=()=>reject(Error("link error"));document.head.append(link)});
                    check(one("REMOTE/revealed.css",0).renderBlockingStatus==="non-blocking","late sheet");
                    const style=document.createElement("style");
                    style.textContent="@import '/fresh.css';";
                    await new Promise((resolve,reject)=>{style.onload=resolve;style.onerror=()=>reject(Error("style error"));document.head.append(style)});
                    one("/fresh.css",200);
                    document.body.dataset.importTiming="ok";
                  } catch(e){document.body.dataset.importTiming=e.message}
                };
                </script>"#.replace("REMOTE",&remote).into_bytes()),
            "/main.css"=>format!("@import '/child.css';@import '{remote}/opaque.css';@import '/child.css';"),
            "/back.css"=>"@import '/private.css';".into(),
            "/private.css"=>"p { height:23px }".into(),
            _=>"p { color: black }".into(),
        };
        ("text/css".into(),"Timing-Allow-Origin: *\r\n".into(),body.into_bytes())
    }).await;
    address.set(page.base.clone()).unwrap();
    let url = Url::parse(&page.base).unwrap();
    let response = fetch(&Request::get(url)).await.unwrap();
    let response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    let rendered =
        super::tests::navigation_timing_snapshot_after(response, "data-import-timing=").await;
    let seen = page.log.lock().unwrap();
    for path in ["/inline.css", "/child.css", "/back.css", "/private.css"] {
        assert_eq!(
            seen.iter().filter(|(url, _)| url == path).count(),
            1,
            "{path}: {seen:?}"
        );
    }
    assert!(
        rendered.contains("data-import-timing=\"ok\""),
        "{rendered} {seen:?}"
    );
}

#[tokio::test]
async fn resource_timing_imports_of_sibling_documents_have_separate_responses() {
    let visits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = visits.clone();
    let site=referer_server::Server::start(move |path|{
        if path=="/edition.css" {
            let height=count.fetch_add(1,std::sync::atomic::Ordering::Relaxed)+21;
            return ("text/css".into(),String::new(),format!("p {{height:{height}px}}").into_bytes());
        }
        ("text/html".into(),String::new(),br#"<!doctype html><body>
            <script>
            onload=async()=>{
              const url=location.origin+'/edition.css';
              const check=(ok,m)=>{if(!ok)throw Error(m)};
              const size=w=>w.getComputedStyle(w.document.querySelector("p")).height;
              const load=async()=>{
                const frame=document.createElement('iframe');
                frame.srcdoc='<!doctype html><head></head><body><p>Article</p>';
                await new Promise(resolve=>{frame.onload=resolve;document.body.append(frame)});
                const w=frame.contentWindow,d=w.document;
                const sheet=d.createElement('style');
                sheet.textContent='@import url("'+url+'");';
                await new Promise((resolve,reject)=>{
                    sheet.onload=resolve;sheet.onerror=()=>reject(Error('import error'));d.head.appendChild(sheet);
                });
                return w;
              };
              try {
                const first=await load();
                check(size(first)==="21px","first height "+size(first));
                const second=await load();
                check(size(second)==="22px","second height "+size(second));
                check(size(first)==="21px","first sheet replaced");
                for(const w of [first,second]) {
                  const entries=w.performance.getEntriesByName(url,"resource");
                  check(entries.length===1&&entries[0].initiatorType==="css","child entries "+entries.length);
                }
                check(!performance.getEntriesByName(url).length,"parent received entry");
                document.body.dataset.editions="ok";
              }catch(e){document.body.dataset.editions=e.message}
            };
            </script>"#.to_vec())
    }).await;
    let url = Url::parse(&site.base).unwrap();
    let response = fetch(&Request::get(url)).await.unwrap();
    let response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    let rendered = super::tests::navigation_timing_snapshot_after(response, "data-editions=").await;
    assert!(
        rendered.contains("data-editions=\"ok\""),
        "{rendered} {:?}",
        site.log.lock().unwrap()
    );
    assert_eq!(visits.load(std::sync::atomic::Ordering::Relaxed), 2);
}

#[tokio::test]
async fn resource_timing_opaque_css_images_render_without_named_entries() {
    // The owner may render an opaque sheet but not learn the URLs it
    // names. Exercise direct, inherited and generated images, a nested
    // import and a border that needs a fetch before there is a paint tile.
    let assets=referer_server::Server::start(|path| {
        let headers="Access-Control-Allow-Origin: *\r\nTiming-Allow-Origin: *\r\n".to_owned();
        let css=match path {
            "/private.css"=>r#"
                #direct { background-image:url(/direct.png); padding:5px; border:8px solid; border-image-source:url(/border.png);border-image-slice:1 }
                #direct::before { content: url(/before.png) }
                #list { list-style-image:url(/marker.png) }
                #inherited { background-image:inherit }
            "#,
            "/imported.css"=>r#"#indirect {background-image:url(/indirect.png)}"#,
            "/public.css"=>r#"#public {background-image:url(/public.png)}"#,
            _=>return ("image/png".into(), headers, crate::img::red_png()),
        };
        ("text/css".into(),headers,css.as_bytes().to_vec())
    }).await;
    let html=r#"<!doctype html>
        <link rel="stylesheet" href="ASSET/private.css">
        <link rel="stylesheet" href="ASSET/public.css" crossorigin>
        <style id=inline>@import 'ASSET/imported.css'; #clean {background-image:url(/page.png)}</style>
        <div id="direct">One<div id="inherited">Two</div></div><ul id=list><li>Item</li></ul>
        <div id="indirect">Three</div><div id="public">Four</div><div id=clean>Five</div>
        <script>
        addEventListener("load",async()=>{
          const entries=url=>performance.getEntriesByName(new URL(url,location.href).href,"resource");
          const check=(v,m)=>{if(!v)throw Error(m)};
          try {
            const css=document.getElementById("inline").sheet;
            css.insertRule("body {color:green}",1);
            for(let i=0;i<200&&(!entries('/page.png').length||!entries('ASSET/public.png').length);i++)
              await new Promise(resolve=>setTimeout(resolve,20));
            await new Promise(resolve=>setTimeout(resolve,80));
            check(entries("/page.png").length===1,"regular inline CSS");
            check(entries("ASSET/public.png").length===1,"CORS stylesheet");
            for(const path of ["direct","before","marker","indirect","border"]) {
              check(!entries("ASSET/"+path+".png").length,"exposed "+path);
            }
            document.body.dataset.cssImages="ok";
          } catch(e){document.body.dataset.cssImages=e.message}
        });
        </script>"#.replace("ASSET",&assets.base);
    let (url, _, server) = serve_counted(
        vec![
            ("/", "text/html", html.into_bytes()),
            ("/page.png", "image/png", crate::img::red_png()),
        ],
        "",
    )
    .await;
    let response = fetch(&Request::get(url)).await.unwrap();
    let response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    let rendered =
        super::tests::navigation_timing_snapshot_after(response, "data-css-images=").await;
    server.abort();
    let requests = assets.log.lock().unwrap();
    assert!(
        rendered.contains("data-css-images=\"ok\""),
        "{rendered} {requests:?}"
    );
    for path in [
        "/direct.png",
        "/before.png",
        "/marker.png",
        "/indirect.png",
        "/border.png",
        "/public.png",
    ] {
        assert_eq!(
            requests.iter().filter(|(url, _)| url == path).count(),
            1,
            "{path}: {requests:?}"
        );
    }
}

#[tokio::test]
async fn resource_timing_non_ok_objects_report_before_error_without_disclosing_cross_origin_status()
{
    let (remote, remote_server) = serve(String::new(), "").await;
    let (allowed, allowed_server) = serve(String::new(), "Timing-Allow-Origin: *\r\n").await;
    let html=r#"<!doctype html><body><script>
    onload=async()=>{
      try {
        for(const base of [location.origin+'/','REMOTE','ALLOWED']) {
          const object=document.createElement('object'), url=base+'missing-object';
          const entries=await new Promise((resolve,reject)=>{
            object.onerror=()=>resolve(performance.getEntriesByName(url,'resource'));
            object.onload=()=>reject(Error('unexpected load'));
            object.data=url;document.body.appendChild(object);
          });
          if(entries.length!==1 || entries[0].initiatorType!=='object') throw Error('object '+entries.length);
          const e=entries[0], same=base===location.origin+'/';
          if(e.responseStatus!==(same?404:0) || e.contentType!==(same?'text/plain':''))
            throw Error('unexpected metadata '+e.responseStatus+' '+e.contentType);
          if(!same && e.decodedBodySize)throw Error('body exposed');
          object.remove();
        }
        document.body.dataset.objectTiming='ok';
      }catch(e){document.body.dataset.objectTiming=e.message}
    };</script>"#.replace("REMOTE",remote.as_str()).replace("ALLOWED",allowed.as_str());
    let (url, server) = serve(html, "").await;
    let response = fetch(&Request::get(url)).await.unwrap();
    let response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    let rendered =
        super::tests::navigation_timing_snapshot_after(response, "data-object-timing=").await;
    for handle in [server, remote_server, allowed_server] {
        handle.abort();
    }
    assert!(rendered.contains("data-object-timing=\"ok\""), "{rendered}");
}

#[tokio::test]
async fn resource_timing_transport_failure_differs_from_policy_denial() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    drop(listener);
    let request = Request::subresource(
        url.clone(),
        &url,
        "empty",
        Some(CredentialsMode::SameOrigin),
    );
    let failure = fetch_script_with_timing(&request).await.unwrap_err();
    let timing = failure
        .timing
        .expect("real failed connection has start/end");
    assert!(timing.response_end >= timing.start_time && timing.start_time > 0.0);
    let data = timing.resource_data(url.as_str(), "fetch");
    assert_eq!(data["requestStart"], 0.0);
    assert_eq!(data["transferSize"], 0);
    assert_eq!(data["responseStatus"], 0);
    let mut rejected = request;
    rejected.fetch_policy = Some(FetchPolicy {
        origin: Url::parse("https://original.test").unwrap(),
        mode: RequestMode::SameOrigin,
        credentials: CredentialsMode::SameOrigin,
    });
    assert!(
        fetch_script_with_timing(&rejected)
            .await
            .unwrap_err()
            .timing
            .is_none()
    );
}

#[tokio::test]
async fn resource_timing_cors_and_tao_are_independent() {
    let (url, server) = serve(
        String::from("original"),
        "Access-Control-Allow-Origin: *\r\n",
    )
    .await;
    let client = Url::parse("http://127.0.0.1:1/").unwrap();
    let request = Request::subresource(
        url.clone(),
        &client,
        "empty",
        Some(CredentialsMode::SameOrigin),
    );
    let response = fetch_script_with_timing(&request).await.unwrap();
    let timing = response.timing.unwrap();
    assert!(!timing.resource_timing_allowed && timing.resource_body_exposed);
    let data = timing.resource_data(url.as_str(), "fetch");
    assert_eq!(data["requestStart"], 0.0);
    assert_eq!(data["responseStatus"], 200);
    assert_eq!(data["decodedBodySize"], 8);
    server.abort();

    let (url, server) = serve(String::from("original"), "Timing-Allow-Origin: *\r\n").await;
    let mut request = Request::subresource(url.clone(), &client, "empty", None);
    request.fetch_policy = Some(FetchPolicy {
        origin: client.clone(),
        mode: RequestMode::NoCors,
        credentials: CredentialsMode::Omit,
    });
    let response = fetch_script_with_timing(&request).await.unwrap();
    assert_eq!(response.status, 0);
    let timing = response.timing.unwrap();
    assert!(timing.resource_timing_allowed && !timing.resource_body_exposed);
    let data = timing.resource_data(url.as_str(), "fetch");
    assert!(data["requestStart"].as_f64().unwrap() > 0.0);
    assert_eq!(data["responseStatus"], 0);
    assert_eq!(data["encodedBodySize"], 0);
    assert_eq!(data["decodedBodySize"], 0);
    assert_eq!(data["transferSize"], 300);
    request.fetch_policy.as_mut().unwrap().mode = RequestMode::Cors;
    request.fetch_metadata.as_mut().unwrap().mode = "cors";
    let failure = fetch_script_with_timing(&request).await.unwrap_err();
    assert_eq!(failure.message, "CORS check failed");
    let timing = failure
        .timing
        .expect("a denied network response has opaque timing");
    let data = timing.resource_data(url.as_str(), "fetch");
    assert_eq!(data["startTime"], data["fetchStart"]);
    assert!(timing.response_end >= timing.start_time && timing.start_time > 0.0);
    assert_eq!(data["requestStart"], 0.0);
    assert_eq!(data["responseStatus"], 0);
    assert_eq!(data["encodedBodySize"], 0);
    assert_eq!(data["decodedBodySize"], 0);
    assert_eq!(data["transferSize"], 0);
    assert_eq!(data["contentType"], "");
    assert_eq!(data["nextHopProtocol"], "");
    server.abort();
}

#[tokio::test]
async fn resource_timing_combines_tao_fields_before_splitting_quoted_strings() {
    let client = Url::parse("http://127.0.0.1:1/").unwrap();
    for (fields, allowed) in [
        ("Timing-Allow-Origin: \"one, *, two\"\r\n", false),
        (
            "Timing-Allow-Origin: \"a\\\", http://127.0.0.1:1, b\"\r\n",
            false,
        ),
        (
            "Timing-Allow-Origin: \"one\r\ntiming-allow-origin: *, two\"\r\n",
            false,
        ),
        (
            "Timing-Allow-Origin: \"one, two\"\r\ntiming-allow-origin: http://127.0.0.1:1\r\n",
            true,
        ),
        ("Timing-Allow-Origin: \"no, *, yes\", \t *\r\n", true),
    ] {
        let (url, server) = serve(String::from("original"), fields).await;
        let request = Request::subresource(url.clone(), &client, "image", None);
        let response = fetch_script_with_timing(&request).await.unwrap();
        server.abort();
        let timing = response.timing.unwrap();
        assert_eq!(timing.resource_timing_allowed, allowed, "{fields}");
        assert!(!timing.resource_body_exposed);
        let data = timing.resource_data(url.as_str(), "img");
        assert_eq!(data["transferSize"], if allowed { 300 } else { 0 });
        assert_eq!(data["encodedBodySize"], 0);
    }
}

#[tokio::test]
async fn resource_timing_real_fetch_and_xhr_finish_before_author_completion() {
    let html = r#"<!doctype html><body><script>
    addEventListener('load',async()=>{
        const check=(v,m)=>{if(!v)throw Error(m)};
        const received=[];
        const observer=new PerformanceObserver(list=>received.push(...list.getEntries()));
        observer.observe({type:'resource'});
        performance.clearResourceTimings();
        await fetch('/data').then(r=>r.text());
        await fetch('/data').then(r=>r.text());
        await new Promise((resolve,reject)=>{const x=new XMLHttpRequest();x.open('GET','/xhr');x.onerror=reject;
            x.onload=()=>{try{check(performance.getEntriesByType('resource').filter(e=>e.initiatorType==='xmlhttprequest').length===1,'XHR entry before load');resolve()}catch(e){reject(e)}};x.send()});
        const rows=performance.getEntriesByType('resource');
        check(rows.length===3,'each real fetch has an entry');
        check(rows.filter(e=>e.initiatorType==='fetch').length===2,'repeat requests');
        check(rows.every(e=>e instanceof PerformanceResourceTiming && e.startTime>=0 && e.duration>=0 &&
            e.fetchStart>=e.startTime && e.requestStart>=e.fetchStart && e.responseStart>=e.requestStart &&
            e.responseEnd>=e.responseStart && e.responseEnd<=performance.now() &&
            e.encodedBodySize===14 && e.decodedBodySize===14 && e.transferSize===314 && e.responseStatus===200),'native measurements');
        setTimeout(()=>{check(received.length===3,'observer deliveries');observer.disconnect();document.body.setAttribute('data-resource-native','ok')},100);
    });</script>"#;
    let (url, server) = serve(String::from(html), "").await;
    let response = fetch(&Request::get(url)).await.unwrap();
    let response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    assert!(
        response
            .js
            .as_ref()
            .is_some_and(|outcome| outcome.errors.is_empty()),
        "original timing page errors: {:?}",
        response.js.as_ref().map(|outcome| &outcome.errors)
    );
    let rendered =
        super::tests::navigation_timing_snapshot_after(response, "data-resource-native=").await;
    server.abort();
    assert!(
        rendered.contains("data-resource-native=\"ok\""),
        "{rendered}"
    );
}

#[tokio::test]
async fn resource_timing_iframe_fetch_belongs_to_the_initiating_global() {
    let child_html = r#"<!doctype html><body><script>
    addEventListener('load', async()=>{
        await fetch('/data').then(r=>r.text());
        const entries=performance.getEntriesByType('resource').filter(e=>e.initiatorType==='fetch');
        const ok=entries.length===1 && entries[0] instanceof PerformanceResourceTiming &&
            entries[0].name===new URL('/data',location.href).href && entries[0].startTime>=0 &&
            entries[0].responseEnd<=performance.now() && entries[0].responseStatus===200;
        parent.postMessage(ok?'original-child-ok':'original-child-failed','*');
    });</script>"#;
    let (child, child_server) = serve(String::from(child_html), "").await;
    let html = r#"<!doctype html><body><script>
    addEventListener('load', async()=>{
        const f=document.createElement('iframe');
        const result=new Promise(resolve=>addEventListener('message',e=>{
            if(e.source===f.contentWindow)resolve(e.data);
        }));
        f.src='CHILD_URL'; document.body.appendChild(f);
        const ok=await result;
        await fetch('/data').then(r=>r.text());
        const entries=performance.getEntriesByType('resource').filter(e=>e.initiatorType==='fetch');
        document.body.setAttribute('data-resource-frame',String(ok==='original-child-ok' &&
            entries.length===1 && entries[0].name===new URL('/data',location.href).href));
    });</script>"#
        .replace("CHILD_URL", child.as_str());
    let (url, server) = serve(html, "").await;
    let response = fetch(&Request::get(url)).await.unwrap();
    let response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    assert!(
        response
            .js
            .as_ref()
            .is_some_and(|outcome| outcome.errors.is_empty())
    );
    let rendered =
        super::tests::navigation_timing_snapshot_after(response, "data-resource-frame=").await;
    server.abort();
    child_server.abort();
    assert!(
        rendered.contains("data-resource-frame=\"true\""),
        "{rendered}"
    );
}

#[tokio::test]
async fn resource_timing_redirect_tao_failure_is_monotone() {
    let (final_url, final_server) =
        serve(String::from("original"), "Timing-Allow-Origin: *\r\n").await;
    let client = Url::parse("http://127.0.0.1:1/").unwrap();
    for explicit in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_url =
            Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let target = final_url.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|b| b == b"\r\n\r\n") {
                let mut bytes = [0; 1024];
                let n = socket.read(&mut bytes).await.unwrap();
                if n == 0 {
                    return;
                }
                request.extend_from_slice(&bytes[..n]);
            }
            let tao = if explicit {
                "Timing-Allow-Origin: *\r\n"
            } else {
                ""
            };
            socket.write_all(format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n{tao}\r\n").as_bytes()).await.unwrap();
        });
        let request = Request::subresource(redirect_url.clone(), &client, "image", None);
        let response = fetch_with_timing(&request, Default::default())
            .await
            .unwrap()
            .response;
        server.await.unwrap();
        let timing = response.timing.unwrap();
        assert_eq!(timing.resource_timing_allowed, explicit);
        let data = timing.resource_data(redirect_url.as_str(), "img");
        if explicit {
            assert!(data["redirectStart"].as_f64().unwrap() > 0.0);
            assert!(data["requestStart"].as_f64().unwrap() > 0.0);
        } else {
            assert_eq!(data["redirectStart"], 0.0);
            assert_eq!(data["requestStart"], 0.0);
            assert_eq!(data["fetchStart"], data["startTime"]);
        }
        assert_eq!(data["decodedBodySize"], 0);
    }
    final_server.abort();
}

type RequestCounts = std::sync::Arc<std::sync::Mutex<HashMap<String, usize>>>;

/// A local origin serving fixed routes and counting each path's requests.
async fn serve_counted(
    routes: Vec<(&'static str, &'static str, Vec<u8>)>,
    extra: &'static str,
) -> (Url, RequestCounts, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let counts = RequestCounts::default();
    let routes = std::sync::Arc::new(routes);
    let served = counts.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (routes, counts) = (routes.clone(), served.clone());
            tokio::spawn(async move {
                let mut request = Vec::new();
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let mut chunk = [0; 2048];
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..n]);
                }
                let path = std::str::from_utf8(&request)
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_string();
                *counts.lock().unwrap().entry(path.clone()).or_default() += 1;
                let (status, mime, body) = routes.iter().find(|(route, ..)| *route == path).map_or(
                    (404, "text/plain", b"missing".to_vec()),
                    |(_, mime, body)| (200, *mime, body.clone()),
                );
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n{extra}\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    (url, counts, server)
}

/// Wait for a live page's rendering to contain `marker`, keeping its actor.
async fn live_html_containing(live: &mut LivePage, marker: &str) -> String {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match live.events.recv().await {
                Some(
                    crate::js::PageEvt::Updated { html, outcome }
                    | crate::js::PageEvt::Static { html, outcome },
                ) => {
                    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
                    if html.contains(marker) {
                        break html;
                    }
                }
                Some(crate::js::PageEvt::Patched { patches, .. }) => {
                    if let Some(patch) = patches
                        .into_iter()
                        .find(|patch| patch.html.contains(marker))
                    {
                        break patch.html;
                    }
                }
                Some(_) => {}
                None => panic!("page actor ended before {marker}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {marker}"))
}

#[tokio::test]
async fn document_images_report_timing_in_their_documents_and_are_fetched_once() {
    // HTML #when-to-obtain-images / #updating-the-image-data: the parser
    // created image's request is its document's own, delays the load event
    // and reports an "img" entry; CSS Images 4 #fetching-images makes a
    // stylesheet image a "css" request of its document; a nested document's
    // image reports to that document (Resource Timing's iframe example);
    // data: URLs report nothing (Fetch #fetch-finale). Frontends then present
    // those responses: each image is requested exactly once.
    let png = crate::img::red_png();
    let html = r#"<!doctype html><head><style>body{background:url(/bg.png)}</style></head><body>
    <img id="parsed" src="/parsed.png"><img id="inline" src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==">
    <template id="inert"><img src="/inert.png"></template><template id="stamp"><img id="cloned" src="/cloned.png"></template>
    <svg width="20" height="20"><image href="/svgimage.png" width="20" height="20"/></svg>
    <iframe id="frame" src="/child"></iframe><script>
    const parsed = document.getElementById('parsed'), inline = document.getElementById('inline');
    const events = [];
    parsed.onload = () => events.push('parsed:' + parsed.complete + ':' + parsed.naturalWidth + ':' + parsed.currentSrc.endsWith('/parsed.png'));
    inline.onload = () => events.push('inline:' + inline.naturalWidth);
    addEventListener('load', async () => {
      try {
        const check = (v, m) => { if (!v) throw Error(m); };
        const entries = name => performance.getEntriesByName(new URL(name, location.href).href, 'resource');
        const wait = async name => { for (let i = 0; i < 250 && !entries(name).length; i++) await new Promise(r => setTimeout(r, 20)); };
        check(events.includes('parsed:true:4:true') && events.includes('inline:1'), 'image loads precede window load: ' + events.join());
        check(entries('/parsed.png').length === 1 && entries('/parsed.png')[0].initiatorType === 'img', 'parser img entry');
        const e = entries('/parsed.png')[0];
        check(e.startTime >= 0 && e.requestStart >= e.fetchStart && e.responseEnd >= e.responseStart && e.responseStatus === 200 && e.decodedBodySize > 0, 'native image timing');
        await wait('/bg.png');
        check(entries('/bg.png').length === 1 && entries('/bg.png')[0].initiatorType === 'css', 'css entry');
        await wait('/svgimage.png');
        check(entries('/svgimage.png').length === 1 && entries('/svgimage.png')[0].initiatorType === 'image', 'SVG image entry');
        check(!performance.getEntriesByType('resource').some(entry => !entry.name.startsWith('http')), 'only HTTP(S) entries');
        const child = document.getElementById('frame').contentWindow;
        check(!entries('/child.png').length, 'nested image not reported to the parent');
        const childEntries = child.performance.getEntriesByType('resource').filter(entry => entry.name.endsWith('/child.png'));
        check(childEntries.length === 1 && childEntries[0].initiatorType === 'img', 'nested image reported to its document');
        const c = child.document.getElementById('c');
        check(c.complete && c.naturalWidth === 4, 'nested image complete before the frame load');
        const childCss = () => child.performance.getEntriesByType('resource').filter(entry => entry.name.endsWith('/childbg.png'));
        for (let i = 0; i < 250 && !childCss().length; i++) await new Promise(r => setTimeout(r, 20));
        check(childCss().length === 1 && childCss()[0].initiatorType === 'css' && !entries('/childbg.png').length,
          'nested stylesheet image reported to its document');
        const late = new Image();
        await new Promise((resolve, reject) => { late.onload = resolve; late.onerror = reject; late.src = '/late.png'; document.body.append(late); });
        check(entries('/late.png').length === 1, 'script-inserted image entry');
        // Fragment parsing and cloning create images that update their data.
        document.body.insertAdjacentHTML('beforeend', '<img id="fragment" src="/fragment.png">');
        const fragment = document.getElementById('fragment');
        check(!fragment.complete && fragment.currentSrc === '', 'created image starts unavailable');
        await new Promise((resolve, reject) => { fragment.onload = resolve; fragment.onerror = reject; });
        document.body.append(document.getElementById('stamp').content.cloneNode(true));
        const cloned = document.getElementById('cloned');
        await new Promise((resolve, reject) => { cloned.onload = resolve; cloned.onerror = reject; });
        check(entries('/fragment.png').length === 1 && entries('/cloned.png').length === 1, 'created image entries');
        check(!entries('/inert.png').length, 'template contents stay inert');
        document.body.setAttribute('data-images', 'ok');
      } catch (error) { document.body.setAttribute('data-images', String(error && error.message || error)); }
    });</script>"#;
    let (url, counts, server) = serve_counted(
        vec![
            ("/", "text/html", html.as_bytes().to_vec()),
            (
                "/child",
                "text/html",
                b"<!doctype html><body style='background:url(/childbg.png)'><img id=c src=/child.png>"
                    .to_vec(),
            ),
            ("/childbg.png", "image/png", png.clone()),
            ("/svgimage.png", "image/png", png.clone()),
            ("/parsed.png", "image/png", png.clone()),
            ("/bg.png", "image/png", png.clone()),
            ("/child.png", "image/png", png.clone()),
            ("/late.png", "image/png", png.clone()),
            ("/fragment.png", "image/png", png.clone()),
            ("/cloned.png", "image/png", png.clone()),
            ("/inert.png", "image/png", png.clone()),
        ],
        "",
    )
    .await;
    let response = fetch(&Request::get(url.clone())).await.unwrap();
    let mut response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    let images = response.images.clone().expect("live document image store");
    let initial = String::from_utf8_lossy(&response.body).into_owned();
    let rendered = if initial.contains("data-images=") {
        initial
    } else {
        let mut live = response
            .live
            .take()
            .expect("pending image work keeps the actor");
        let rendered = live_html_containing(&mut live, "data-images=").await;
        drop(live);
        rendered
    };
    assert!(rendered.contains("data-images=\"ok\""), "{rendered}");
    // A frontend presenting the rendering joins the document's responses.
    for path in ["/parsed.png", "/bg.png", "/child.png", "/late.png"] {
        let source = url.join(path).unwrap();
        let bytes = fetch_presentation_image(
            &url,
            source.as_str(),
            None,
            Some(&images),
            false,
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(&bytes[..], &png[..], "{path}");
    }
    server.abort();
    let counts = counts.lock().unwrap().clone();
    for path in [
        "/parsed.png",
        "/bg.png",
        "/svgimage.png",
        "/child.png",
        "/childbg.png",
        "/late.png",
        "/fragment.png",
        "/cloned.png",
    ] {
        assert_eq!(counts.get(path), Some(&1), "{path} requests: {counts:?}");
    }
    assert_eq!(counts.get("/inert.png"), None, "{counts:?}");
}

#[tokio::test]
async fn lazy_images_load_near_the_viewport_without_delaying_load() {
    // HTML #lazy-loading-attributes: a lazy image's request waits for the
    // lazy load intersection observer, and lazy images never delay the load
    // event (#updating-the-image-data's "delay load event").
    let png = crate::img::red_png();
    let html = r#"<!doctype html><body style="margin:0"><img id="near" loading="lazy" src="/near.png" width="10" height="10">
    <div style="height:30000px"></div><img id="far" loading="lazy" src="/far.png" width="10" height="10"><script>
    const near = document.getElementById('near'), far = document.getElementById('far');
    far.onload = () => document.body.setAttribute('data-far', 'loaded:' + far.complete);
    near.onload = () => document.body.setAttribute('data-near', 'loaded');
    addEventListener('load', () => document.body.setAttribute('data-load', String(far.complete)));
    </script>"#;
    let (url, counts, server) = serve_counted(
        vec![
            ("/", "text/html", html.as_bytes().to_vec()),
            ("/near.png", "image/png", png.clone()),
            ("/far.png", "image/png", png.clone()),
        ],
        "",
    )
    .await;
    let response = fetch(&Request::get(url.clone())).await.unwrap();
    let mut response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    let mut live = response.live.take().expect("lazy images keep the actor");
    let loaded = live_html_containing(&mut live, "data-near=").await;
    assert!(loaded.contains("data-near=\"loaded\""), "{loaded}");
    let loaded = if loaded.contains("data-load=") {
        loaded
    } else {
        live_html_containing(&mut live, "data-load=").await
    };
    assert!(loaded.contains("data-load=\"false\""), "{loaded}");
    assert_eq!(counts.lock().unwrap().get("/far.png"), None);
    live.handle
        .try_send_user(crate::js::PageCmd::Scroll { x: 0., y: 30000. })
        .unwrap();
    let scrolled = live_html_containing(&mut live, "data-far=").await;
    assert!(scrolled.contains("data-far=\"loaded:true\""), "{scrolled}");
    drop(live);
    server.abort();
    let counts = counts.lock().unwrap().clone();
    assert_eq!(counts.get("/near.png"), Some(&1), "{counts:?}");
    assert_eq!(counts.get("/far.png"), Some(&1), "{counts:?}");
}

#[tokio::test]
async fn cross_origin_image_timing_keeps_timing_allow_origin_privacy() {
    // Resource Timing #sec-timing-allow-origin / Fetch "create an opaque
    // timing info": a cross-origin image without TAO exposes only start and
    // end; TAO grants detail. A no-CORS response never exposes sizes.
    let png = crate::img::red_png();
    let (opaque, _, opaque_server) =
        serve_counted(vec![("/pixel.png", "image/png", png.clone())], "").await;
    let (allowed, _, allowed_server) = serve_counted(
        vec![("/pixel.png", "image/png", png.clone())],
        "Timing-Allow-Origin: *\r\n",
    )
    .await;
    let html = r#"<!doctype html><body><img src="OPAQUE"><img src="ALLOWED"><script>
    addEventListener('load', () => {
      try {
        const check = (v, m) => { if (!v) throw Error(m); };
        const [o] = performance.getEntriesByName('OPAQUE'), [a] = performance.getEntriesByName('ALLOWED');
        check(o && o.initiatorType === 'img' && a && a.initiatorType === 'img', 'entries');
        check(o.responseEnd >= o.startTime && o.fetchStart === o.startTime && o.requestStart === 0 &&
          o.responseStart === 0 && o.transferSize === 0 && o.decodedBodySize === 0 && o.nextHopProtocol === '', 'opaque timing');
        check(a.requestStart > 0 && a.responseStart >= a.requestStart && a.nextHopProtocol !== '' &&
          a.encodedBodySize === 0 && a.decodedBodySize === 0 && a.transferSize === 300, 'TAO timing without body sizes');
        document.body.setAttribute('data-tao', 'ok');
      } catch (error) { document.body.setAttribute('data-tao', String(error && error.message || error)); }
    });</script>"#
        .replace("OPAQUE", opaque.join("pixel.png").unwrap().as_str())
        .replace("ALLOWED", allowed.join("pixel.png").unwrap().as_str());
    let (url, _, server) = serve_counted(vec![("/", "text/html", html.into_bytes())], "").await;
    let response = fetch(&Request::get(url)).await.unwrap();
    let response = execute_js(response, (80, 24), (8, 16), Default::default()).await;
    let rendered = super::tests::navigation_timing_snapshot_after(response, "data-tao=").await;
    server.abort();
    opaque_server.abort();
    allowed_server.abort();
    assert!(rendered.contains("data-tao=\"ok\""), "{rendered}");
}
