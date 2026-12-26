//! In-process Salvo costs. Run with cargo run -p gatel-http --release --example route_cost.
#![forbid(unsafe_code)]

use gatel_http::{Dispatcher, PreparedRoute, PreparedSite};
use gatel_model::{Hasher, Snapshot, SourceId, SourceRev, SourceSnapshot};
use gatel_plan::{Registry, compile, normalize};
use gatel_plugin_runtime::{ExecutionIdentity, RequestContext, RequestMatch};
use salvo_core::{
    Depot, FlowCtrl, Handler, Service, async_trait,
    http::{ReqBody, Request, Response, StatusCode, uri::Scheme},
    routing::PathState,
};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};
use std::{alloc::System, fmt::Write, hint::black_box, sync::Arc, time::Instant};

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
    let input = snapshot(&text);
    let start = Instant::now();
    let plan = compile(Arc::new(normalize(&input, reg).unwrap()), reg);
    let compile_ms = start.elapsed().as_secs_f64() * 1000.0;
    if count == 10000 {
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
                    .map(|r| PreparedRoute {
                        execution,
                        id: r.id.clone(),
                        path: r.path.clone(),
                        methods: r.methods.clone(),
                        matchers: r.matchers.clone(),
                        chain: chain.clone(),
                        terminal_name: "bench",
                        metrics: Arc::default(),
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
    if count == 10000 {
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
}
