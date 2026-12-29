//! In-process Salvo costs. Run with cargo run -p gatel-http --release --example route_cost.
#![forbid(unsafe_code)]

use std::alloc::System;
use std::fmt::Write;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use gatel_http::{Dispatcher, PreparedRoute, PreparedSite};
use gatel_model::{Hasher, Snapshot, SourceId, SourceRev, SourceSnapshot};
use gatel_plan::{Registry, compile, normalize};
use gatel_plugin_runtime::{ExecutionIdentity, RequestContext, RequestMatch};
use salvo_core::http::uri::Scheme;
use salvo_core::http::{ReqBody, Request, Response, StatusCode};
use salvo_core::routing::PathState;
use salvo_core::{Depot, FlowCtrl, Handler, Service, async_trait};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

// Prepare fresh input outside the timer. Count calls, not net live objects.
macro_rules! measure {
    ($name:expr, $n:expr, $index:pat => $setup:expr, $item:pat => $operation:expr) => {{
        let mut results = Vec::new();
        for _ in 0..5 {
            let inputs = (0..$n).map(|$index| $setup).collect::<Vec<_>>();
            let region = Region::new(GLOBAL);
            let start = Instant::now();
            for $item in inputs {
                black_box($operation);
            }
            let elapsed = start.elapsed().as_nanos() as f64 / $n as f64;
            let stats = region.change();
            results.push((
                elapsed,
                stats.allocations as f64 / $n as f64,
                stats.reallocations as f64 / $n as f64,
            ));
        }
        results.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (ns, alloc, realloc) = results[2];
        println!(
            "{:33} {ns:10.1} ns  {alloc:7.2} alloc  {realloc:6.2} realloc",
            $name
        );
    }};
}

struct Pass;
#[async_trait]
impl Handler for Pass {
    async fn handle(&self, r: &mut Request, d: &mut Depot, s: &mut Response, c: &mut FlowCtrl) {
        black_box(RequestContext::get(d).unwrap());
        c.call_next(r, d, s).await;
    }
}
struct End;
#[async_trait]
impl Handler for End {
    async fn handle(&self, _: &mut Request, d: &mut Depot, s: &mut Response, _: &mut FlowCtrl) {
        let matched = RequestContext::get(d).unwrap().matched.as_ref().unwrap();
        s.status_code(match matched.route.as_deref() {
            Some("special") => StatusCode::ACCEPTED,
            Some(_) => StatusCode::NO_CONTENT,
            None => StatusCode::NOT_FOUND,
        });
    }
}

fn wire(host: &str, path: &str) -> http::Request<ReqBody> {
    http::Request::builder()
        .uri(path)
        .header("host", host)
        .header("x-flag", "on")
        .body(ReqBody::None)
        .unwrap()
}
fn request(host: &str, path: &str) -> Request {
    Request::from_hyper(wire(host, path), Scheme::HTTP)
}

fn snapshot(text: &str) -> Snapshot {
    let nodes = gatel_kdl::lower(text, "bench.kdl").unwrap();
    let mut h = Hasher::new();
    h.update_str(text);
    Snapshot::new().with(SourceSnapshot::new(
        SourceId::file("main"),
        SourceRev(1),
        h.finish(),
        nodes,
    ))
}

fn fixture(
    reg: &Registry,
    sites: usize,
    count: usize,
    exact: bool,
    predicates: bool,
    hoops: usize,
) -> Service {
    let mut text = String::from("global { http \":8080\" }\n");
    for i in 0..sites {
        let host = if exact {
            format!("s{i:04}.test")
        } else {
            "*".into()
        };
        writeln!(text, "site \"{host}\" {{").unwrap();
        for j in 0..count {
            writeln!(text, r#"route "/r{j:05}" id="r{i:04}-{j:05}" {{ respond "ok" }}"#).unwrap();
        }
        if predicates {
            text.push_str(
                "route \"/r00000\" id=\"special\" priority=1 { match header=\"x-flag=on\"; respond \"a\" }\n",
            );
            text.push_str("route \"/r00000\" id=\"other\" { match query=\"debug\"; respond \"b\" }\n");
        }
        text.push_str("}\n");
    }
    build_service(reg, &text, hoops, count == 10000)
}

fn build_service(reg: &Registry, text: &str, hoops: usize, diagnose: bool) -> Service {
    let input = snapshot(text);
    let start = Instant::now();
    let plan = compile(Arc::new(normalize(&input, reg).unwrap()), reg);
    let compile_ms = start.elapsed().as_secs_f64() * 1000.0;
    if diagnose {
        let conflict = snapshot(&text.replacen(
            "}\n}\n",
            "}\nroute \"/r09999\" id=\"dup\" { respond \"dup\" }\n}\n",
            1,
        ));
        let start = Instant::now();
        let errors = normalize(&conflict, reg).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|d| d.message.contains("same requests") && d.related.is_some())
        );
        println!(
            "10k duplicate diagnosis {:.2} ms",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
    let execution = ExecutionIdentity(Hasher::new().finish());
    let mut chain: Vec<Arc<dyn Handler>> = Vec::new();
    for _ in 0..hoops {
        chain.push(Arc::new(Pass));
    }
    chain.push(Arc::new(End));
    let executor = gatel_plugin_runtime::blocking::Executor::process_default();
    let dispatcher = Dispatcher {
        sites: plan.listeners[0]
            .sites
            .iter()
            .map(|site| PreparedSite {
                id: site.id.clone(),
                host: site.host.clone(),
                fallback_execution: execution,
                fallback: chain.clone(),
                routes: site
                    .routes
                    .iter()
                    .map(|r| {
                        let mut matchers = r.matchers.clone();
                        let filesystem = gatel_http::dispatch::FilePredicate::prepare(
                            &mut matchers,
                            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
                            &executor,
                        )
                        .unwrap();
                        PreparedRoute {
                            execution,
                            id: r.id.clone(),
                            path: r.path.clone(),
                            methods: r.methods.clone(),
                            matchers,
                            filesystem,
                            chain: chain.clone(),
                            terminal_name: "bench",
                            metrics: Arc::default(),
                        }
                    })
                    .collect(),
            })
            .collect(),
        tls: false,
        trusted_proxies: vec![],
        max_body: u64::MAX,
        challenges: gatel_tls::Challenges::new(),
        metrics: Arc::default(),
    };
    let start = Instant::now();
    let service = Service::new(dispatcher.into_router().unwrap());
    if diagnose {
        println!(
            "10k normalize + compile {compile_ms:.2} ms, lower to Router {:.2} ms",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
    service
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let reg = Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .build()
        .unwrap();
    let host = "s0000.test";
    let path = "/r00000";
    let identity = Arc::new(RequestMatch {
        site: host.into(),
        route: Some("r0000-00000".into()),
        execution: ExecutionIdentity(Hasher::new().finish()),
    });
    let context = || {
        let mut ctx = RequestContext::new(None, false);
        ctx.matched = Some(identity.clone());
        ctx
    };
    let depot = || {
        let mut d = Depot::new();
        context().install(&mut d);
        d
    };
    let service = fixture(&reg, 1, 1, true, false, 0);
    let router = service.router();
    let terminal: Arc<dyn Handler> = Arc::new(End);
    measure!("Hyper -> Request",10000,_=>wire(host,path),r=>Request::from_hyper(r,Scheme::HTTP));
    measure!("Depot install + read",10000,_=>Depot::new(),mut d=>{
        context().install(&mut d);
        black_box(RequestContext::get(&d).unwrap());
    });
    measure!("Router::detect (public API)",10000,_=>request(host,path),mut r=>router.detect(&mut r,&mut PathState::from_borrowed_path(path)).await.unwrap());
    measure!("Handler::handle terminal",10000,_=>(request(host,path),depot(),Response::new(),FlowCtrl::new(vec![])),
        (mut r,mut d,mut s,mut ctrl)=>terminal.handle(&mut r,&mut d,&mut s,&mut ctrl).await);

    for (name, sites, count, exact, pred, hoops) in [
        ("any", 1, 1, false, false, 0),
        ("exact", 1, 1, true, false, 0),
        ("64 sites last", 64, 1, true, false, 0),
        ("two predicates", 1, 1, true, true, 0),
        ("four hoops", 1, 1, true, false, 4),
        ("10k any", 1, 10000, false, false, 0),
        ("10k exact", 1, 10000, true, false, 0),
        ("10k conditional", 1, 10000, true, true, 0),
    ] {
        let service = fixture(&reg, sites, count, exact, pred, hoops);
        let start = Instant::now();
        let plan = service.router_compilation();
        println!(
            "{name} {plan:?}, Salvo compilation {:.3} ms",
            start.elapsed().as_secs_f64() * 1000.0
        );
        let host = format!("s{:04}.test", sites - 1);
        let run = async |r: Request, expected| {
            let res = service.handle(r).await;
            assert_eq!(res.status_code, Some(expected));
            black_box(res);
        };
        let status = if pred {
            StatusCode::ACCEPTED
        } else {
            StatusCode::NO_CONTENT
        };
        run(request(&host, path), status).await;
        let n = if count > 1 { 400 } else { 4000 };
        measure!(name,n,_=>request(&host,path),r=>run(r,status).await);
        if pred {
            measure!("condition fallback",n,_=>{let mut r=request(&host,path);r.headers_mut().remove("x-flag");r},r=>run(r,StatusCode::NO_CONTENT).await);
            run(request(&host, "/r00000?debug"), StatusCode::ACCEPTED).await;
        }
        if count > 1 {
            measure!(format!("{name} last"),n,_=>request(&host,"/r09999"),r=>run(r,StatusCode::NO_CONTENT).await);
            measure!(format!("{name} 90% first"),n,i=>request(&host,if i%10==0 {"/r09999"} else {path}),r=>{let expected=if r.uri().path()==path {status} else {StatusCode::NO_CONTENT};run(r,expected).await});
        }
    }

    // Use separate fixtures so a broader route cannot hide an incorrect miss.
    for (name, pattern, hit, miss) in [
        ("legacy subtree", "/api/*", "/api/a/b", "/apix"),
        ("native subtree", "/api/{**rest}", "/api/a/b", "/apix"),
        ("descendants", "/api/{*+rest}", "/api/a/b", "/api"),
        ("optional segment", "/api/{*?item}", "/api/a", "/api/a/b"),
        ("one segment", "/api/{id}", "/api/42", "/api/a/b"),
        ("numeric", "/api/{id:num}", "/api/42", "/api/xyz"),
        ("mixed", "/api/{name}.css", "/api/app.css", "/api/app.js"),
        ("regex", "/api/{slug|[a-z]+}", "/api/abc", "/api/42"),
        ("decoded separator", "/api/{id}", "/api%2F42", "/api%2Fx/y"),
        (
            "decoded subtree",
            "/files/{**rest}",
            "/files%2F%252F/a%20b/%E7%8C%AB/",
            "/filesx",
        ),
        (
            "decoded mixed tail",
            "/api/first{id}world{**rest}",
            "/api%2Ffirst%2520worldreport",
            "/api%2Fother",
        ),
    ] {
        let text = format!(
            r#"global {{ http ":8080" }}
site "{host}" {{ route "{pattern}" {{ respond "ok" }} }}"#
        );
        let service = build_service(&reg, &text, 0, false);
        assert_eq!(
            service.handle(request(host, miss)).await.status_code,
            Some(StatusCode::NOT_FOUND),
            "{name}"
        );
        measure!(name,4000,_=>request(host,hit),r=>{
            let res=service.handle(r).await;
            assert_eq!(res.status_code,Some(StatusCode::NO_CONTENT),"{name}");
            black_box(res);
        });
    }
    let mut text = format!("global {{ http \":8080\" }}\nsite \"{host}\" {{\n");
    for i in 0..10000 {
        writeln!(text, r#"route "/r{i:05}/{{id}}" {{ respond "ok" }}"#).unwrap();
    }
    text.push('}');
    let service = build_service(&reg, &text, 0, false);
    println!("10k parameters {:?}", service.router_compilation());
    measure!("10k parameters last",4000,_=>request(host,"/r09999/42"),r=>{
        let res=service.handle(r).await;
        assert_eq!(res.status_code,Some(StatusCode::NO_CONTENT));
        black_box(res);
    });

    // Probe real entries in the crate directory. The terminal does no file I/O.
    for (kind, hit, miss) in [
        ("file", "/Cargo.toml", "/src"),
        ("directory", "/src", "/Cargo.toml"),
    ] {
        let text = format!(
            r#"global {{ http ":8080" }}
site "{host}" {{ route "/{{entry}}" {{ match {kind}="exists" root="."; respond "ok" }} }}"#
        );
        let service = build_service(&reg, &text, 0, false);
        assert_eq!(
            service.handle(request(host, miss)).await.status_code,
            Some(StatusCode::NOT_FOUND)
        );
        measure!(format!("probe {kind}"),400,_=>request(host,hit),r=>{
            let res=service.handle(r).await;
            assert_eq!(res.status_code,Some(StatusCode::NO_CONTENT));
            black_box(res);
        });
    }
}
