//! The server behind the page: this machine only, and only for whoever has the address.

use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use h1_core::doc::Document;
use h1_core::error::{Error, Result};

use crate::book::Book;
use crate::desk::{Answer, Rush};
use crate::http::{Failure, Method, Request, Requests, Response};
use crate::json;
use crate::search::Phrase;

const PAGE: &str = include_str!("../ui/visor.html");
const SCRIPT: &str = include_str!("../ui/visor.js");
const STYLE: &str = include_str!("../ui/visor.css");
const ICON: &str = include_str!("../ui/icono.svg");
/// The page runs its own script and shows what this server gives it, and nothing else.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; \
                      base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// A connection may be quiet this long between requests.
const QUIET: Duration = Duration::from_secs(120);
const MAX_CONNECTIONS: usize = 64;
/// After the last tab says goodbye: reloading one says it too, and comes back at once.
const GRACE: Duration = Duration::from_secs(3);
/// After the browser goes without a word. It may have crashed, or put the tab to sleep to save
/// memory, and in both cases the page comes back when the person does.
const VIGIL: Duration = Duration::from_secs(3600);
/// Files up to this size are read into memory. A bigger one is mapped, and must not be overwritten
/// while it is open.
const MAX_READ: u64 = 1 << 30;
const STACK: usize = 64 << 20;

pub struct Options {
    pub path: PathBuf,
    /// Port to listen on; 0 for any that is free.
    pub port: u16,
    pub password: Option<Vec<u8>>,
}

/// A document being served to the browser.
pub struct Viewer {
    listener: TcpListener,
    site: Arc<Site>,
}

struct Site {
    path: PathBuf,
    name: String,
    addr: SocketAddr,
    /// What every address starts with, and nobody can guess.
    token: String,
    /// `None` while the password is missing.
    book: Mutex<Option<Arc<Book>>>,
    tabs: Mutex<Tabs>,
    changed: Condvar,
    ended: AtomicBool,
    connections: AtomicUsize,
}

#[derive(Default)]
struct Tabs {
    open: HashSet<String>,
    /// Connections that a browser holds for as long as it lives.
    lines: usize,
    /// Since when nobody is there, and how long to wait for them.
    left: Option<(Instant, Duration)>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Opens a document. The password may have been typed for UTF-8 or for the older one-byte encodings.
pub fn load(path: &Path, password: Option<&[u8]>) -> Result<Document> {
    let open = |password: &[u8]| {
        let size = std::fs::metadata(path)?.len();
        catch_unwind(AssertUnwindSafe(|| match size <= MAX_READ {
            // Not mapped: programs that make PDFs write over the file somebody is looking at.
            true => Document::from_bytes_with_password(std::fs::read(path)?, password),
            false => Document::open_with_password(path, password),
        }))
        .unwrap_or_else(|_| Err(Error::new("error interno al leer el documento")))
    };
    let password = password.unwrap_or(b"");
    let first = open(password);
    let wrong = first.as_ref().is_err_and(Document::is_password_error);
    let narrow: Option<Vec<u8>> =
        std::str::from_utf8(password).ok().and_then(|p| p.chars().map(|c| u8::try_from(u32::from(c)).ok()).collect());
    match narrow.filter(|n| wrong && n != password) {
        Some(n) => open(&n),
        None => first,
    }
}

/// 128 bits nobody can guess: the standard library keys its hash tables with random numbers of the
/// operating system, and this is what comes out of that keyed function.
fn token() -> String {
    let keys = RandomState::new();
    let part = |n: u8| {
        let mut h = keys.build_hasher();
        h.write_u8(n);
        h.finish()
    };
    format!("{:016x}{:016x}", part(1), part(2))
}

impl Viewer {
    /// Opens the document and starts listening. A wrong password is an error; a missing one is
    /// asked for in the page.
    pub fn start(options: &Options) -> Result<Viewer> {
        let book = match load(&options.path, options.password.as_deref()) {
            Ok(d) => Some(Book::new(d)),
            Err(e) if Document::is_password_error(&e) && options.password.is_none() => None,
            Err(e) => return Err(e),
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, options.port))?;
        let site = Arc::new(Site {
            name: options.path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            path: options.path.clone(),
            addr: listener.local_addr()?,
            token: token(),
            book: Mutex::new(book),
            tabs: Mutex::default(),
            changed: Condvar::new(),
            ended: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
        });
        Ok(Viewer { listener, site })
    }

    pub fn url(&self) -> String {
        format!("http://{}/{}/", self.site.addr, self.site.token)
    }

    /// Answers until the last tab is closed.
    pub fn run(self) {
        let site = self.site.clone();
        thread::spawn(move || site.wait_for_goodbye());
        for stream in self.listener.incoming() {
            if self.site.ended.load(Ordering::Acquire) {
                break;
            }
            let Ok(stream) = stream else {
                // Out of files, most likely: some will be closed soon.
                thread::sleep(Duration::from_millis(50));
                continue;
            };
            let site = self.site.clone();
            if site.connections.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                site.connections.fetch_sub(1, Ordering::AcqRel);
                continue;
            }
            let talk = move || {
                let _ = catch_unwind(AssertUnwindSafe(|| site.converse(&stream)));
                site.connections.fetch_sub(1, Ordering::AcqRel);
            };
            if thread::Builder::new().stack_size(STACK).spawn(talk).is_err() {
                self.site.connections.fetch_sub(1, Ordering::AcqRel);
            }
        }
        if let Some(book) = lock(&self.site.book).take() {
            book.close();
        }
    }
}

/// Shows an address in the browser of the person; false when there is no way to.
pub fn open_browser(url: &str) -> bool {
    let mut command = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        let mut c = Command::new("cmd");
        // `start` takes the first thing in quotes for the title of a window.
        c.args(["/c", "start", ""]);
        c
    } else {
        Command::new("xdg-open")
    };
    let child = command.arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    match child {
        Ok(mut child) => {
            // Some of these stay for as long as the browser does.
            thread::spawn(move || child.wait());
            true
        }
        Err(_) => false,
    }
}

/// Whether the other side has hung up, with nothing read from the connection.
fn hung_up(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let got = stream.peek(&mut [0]);
    let _ = stream.set_nonblocking(false);
    match got {
        Ok(n) => n == 0,
        Err(e) => e.kind() != io::ErrorKind::WouldBlock,
    }
}

impl Site {
    fn wait_for_goodbye(&self) {
        let mut tabs = lock(&self.tabs);
        loop {
            let wait = match tabs.left {
                Some((t, patience)) if t.elapsed() >= patience => break,
                Some((t, patience)) => patience.saturating_sub(t.elapsed()),
                None => Duration::from_secs(3600),
            };
            tabs = self.changed.wait_timeout(tabs, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(tabs);
        self.ended.store(true, Ordering::Release);
        // So that the listener stops waiting for a connection.
        let _ = TcpStream::connect(self.addr);
    }

    fn converse(&self, stream: &TcpStream) {
        // Answers are written whole; holding back the last piece of one only makes it late.
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(QUIET));
        let _ = stream.set_write_timeout(Some(QUIET));
        let mut requests = Requests::new();
        loop {
            let request = match requests.next(&mut &*stream) {
                Ok(Some(r)) => r,
                Err(Failure::Refused(status)) => {
                    let _ = Response::error(status, "petición no válida").send(&mut &*stream, false, false);
                    return;
                }
                Ok(None) | Err(Failure::Lost) => return,
            };
            let mut gone = || !requests.pending() && hung_up(stream);
            let answer = catch_unwind(AssertUnwindSafe(|| self.answer(&request, &mut gone)));
            let answer = match answer {
                Ok(Some(r)) => r,
                Ok(None) => return,
                Err(_) => Response::error(500, "error interno"),
            };
            let sent = answer.send(&mut &*stream, request.keep, request.method == Method::Head).is_ok();
            if sent && answer.open {
                self.hold(stream);
            }
            if !sent || answer.open || !request.keep {
                return;
            }
        }
    }

    /// `None` when nobody is waiting for the answer any more.
    fn answer(&self, r: &Request, gone: &mut dyn FnMut() -> bool) -> Option<Response> {
        // Another name for this address in the Host header is another site trying to pass for this one.
        let ours = |host: &str| {
            let port = host.strip_prefix("127.0.0.1:").or_else(|| host.strip_prefix("localhost:"));
            port.is_some_and(|p| p == self.addr.port().to_string())
        };
        let foreign = |origin: &str| !origin.strip_prefix("http://").is_some_and(ours);
        if !r.header("host").is_some_and(ours) || r.header("origin").is_some_and(foreign) {
            return Some(Response::error(403, "prohibido"));
        }
        let missing = || Response::error(404, "no existe");
        let Some(what) = r.path.strip_prefix('/').and_then(|p| p.strip_prefix(self.token.as_str())) else {
            return Some(missing());
        };
        self.stay();
        if r.method == Method::Post {
            return Some(match what {
                "/adios" => {
                    self.goodbye(r.param("pestana").unwrap_or(""));
                    Response::new(204, "text/plain", "")
                }
                "/clave" => self.unlock(&r.body),
                _ => missing(),
            });
        }
        Some(match what {
            "" => Response::new(302, "text/plain", "").with("Location", format!("/{}/", self.token)),
            "/" => Response::new(200, "text/html; charset=utf-8", PAGE).with("Content-Security-Policy", POLICY),
            "/visor.js" => Response::new(200, "text/javascript; charset=utf-8", SCRIPT),
            "/visor.css" => Response::new(200, "text/css; charset=utf-8", STYLE),
            "/linea" => Response::line(),
            "/icono.svg" => Response::new(200, "image/svg+xml", ICON),
            _ => {
                let book = lock(&self.book).clone();
                let Some(book) = book else {
                    let mut name = String::from("{\"nombre\":");
                    json::string(&mut name, &self.name);
                    name.push('}');
                    if what == "/documento" {
                        self.hello(r.param("pestana"));
                    }
                    return Some(Response::new(423, "application/json", name));
                };
                return self.of_book(&book, what, r, gone).unwrap_or_else(|| Some(missing()));
            }
        })
    }

    /// What needs an open document; `None` for an address that means nothing.
    fn of_book(&self, book: &Book, what: &str, r: &Request, gone: &mut dyn FnMut() -> bool) -> Option<Option<Response>> {
        let rush = match r.param("prisa") {
            Some("2") => Rush::Later,
            Some("1") => Rush::Soon,
            _ => Rush::Now,
        };
        let text = |a: Answer<String>| match a {
            Answer::Ready(s) => Some(Response::json(Arc::unwrap_or_clone(s))),
            Answer::Failed(e) => Some(Response::error(500, &e)),
            Answer::Gone => None,
        };
        // A page the document does not have is an address that means nothing.
        let page = || r.number("p").filter(|&p| book.has(p));
        Some(match what {
            "/documento" => {
                self.hello(r.param("pestana"));
                Some(Response::json(book.describe(&self.name)))
            }
            "/losa" => {
                let (page, side) = (page()?, r.number("lado")?);
                match book.tile(page, side, [r.number("x")?, r.number("y")?], rush, gone) {
                    Answer::Ready(t) => {
                        let t = Arc::into_inner(t)?;
                        let out = Response::new(200, "image/bmp", t.image);
                        Some(if t.partial { out.with("X-Incompleta", "1") } else { out })
                    }
                    Answer::Failed(e) => Some(Response::error(500, &e)),
                    Answer::Gone => None,
                }
            }
            "/pagina" => text(book.layer(page()?, rush, gone)),
            "/indice" => Some(Response::json(book.outline())),
            "/buscar" => {
                let on = |name| r.param(name) == Some("1");
                match Phrase::new(r.param("q")?, on("mayusculas"), on("palabras")) {
                    Some(phrase) => text(book.search(&phrase, r.number("desde")?, gone)),
                    None => Some(Response::json("{\"hallados\":[],\"sigue\":null}".to_string())),
                }
            }
            "/texto" => match book.all_text(gone) {
                Answer::Ready(t) => Some(Response::new(200, "text/plain; charset=utf-8", Arc::unwrap_or_clone(t))),
                Answer::Failed(e) => Some(Response::error(500, &e)),
                Answer::Gone => None,
            },
            _ => return None,
        })
    }

    fn hello(&self, tab: Option<&str>) {
        let mut tabs = lock(&self.tabs);
        if let Some(tab) = tab.filter(|t| (1..=64).contains(&t.len())) {
            if tabs.open.len() < 4096 {
                tabs.open.insert(tab.to_string());
            }
            tabs.left = None;
        }
    }

    fn goodbye(&self, tab: &str) {
        let mut tabs = lock(&self.tabs);
        if tabs.open.remove(tab) && tabs.open.is_empty() {
            tabs.left = Some((Instant::now(), GRACE));
            self.changed.notify_all();
        }
    }

    /// Stays on a connection that one of the tabs keeps open for all of them. Its end tells of a
    /// browser that has gone without saying goodbye.
    fn hold(&self, stream: &TcpStream) {
        {
            let mut tabs = lock(&self.tabs);
            tabs.lines += 1;
            // The goodbye of the last tab may get here before its line does, and still stands.
            if !tabs.open.is_empty() {
                tabs.left = None;
            }
        }
        while !self.ended.load(Ordering::Acquire) && !hung_up(stream) {
            thread::sleep(Duration::from_millis(500));
        }
        let mut tabs = lock(&self.tabs);
        tabs.lines -= 1;
        if tabs.lines == 0 && tabs.left.is_none() {
            tabs.left = Some((Instant::now(), VIGIL));
            self.changed.notify_all();
        }
    }

    /// Somebody is still asking for things.
    fn stay(&self) {
        let mut tabs = lock(&self.tabs);
        let Some((since, patience)) = tabs.left else { return };
        if patience == VIGIL && since.elapsed() > GRACE {
            // The tabs from before went with their browser.
            tabs.open.clear();
        }
        tabs.left = Some((Instant::now(), patience));
    }

    fn unlock(&self, password: &[u8]) -> Response {
        let mut book = lock(&self.book);
        if book.is_none() {
            match load(&self.path, Some(password)) {
                Ok(d) => *book = Some(Book::new(d)),
                Err(e) if Document::is_password_error(&e) => return Response::error(403, "La contraseña no es correcta"),
                Err(e) => return Response::error(500, &e.msg),
            }
        }
        Response::new(204, "text/plain", "")
    }
}
