//! The whole viewer, spoken to over its socket the way the page does.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use h1_core::doc::Document;
use h1_render::Renderer;
use h1_view::{Options, Viewer};

/// See `h1-core/tests/password.rs`; the password is `hola`.
const ENCRYPTED: &str = "%PDF-1.4
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Contents 4 0 R>>endobj
4 0 obj<</Length 66/Filter/ASCIIHexDecode/Plain true>>stream
ecefbabe8719207f864e192eb0e0566abb8216d0f9089bef60444ece7133f2621a
endstream endobj
5 0 obj<</Title<7bff6e47087297>>>endobj
6 0 obj<</Filter/Standard/V 1/R 2/P -4
/O<edf67c8adb8e6558aa1a30e2429065d139696f82c33feff3695d21ffaf63970b>
/U<6a657848fdba532c7a8ef5a1739ad38e6bd103f6118426a50a04df7d649bc6c0>>>endobj
trailer<</Root 1 0 R/Info 5 0 R/Encrypt 6 0 R/ID[<30313233343536373839616263646566><30>]>>
%%EOF";

fn stream(data: &str) -> String {
    format!("<</Length {}>>stream\n{data}\nendstream", data.len())
}

/// Three pages with text, an outline, links, and labels i, 1, 2.
fn book() -> String {
    let objects = [
        "<</Type/Catalog/Pages 2 0 R/Outlines 9 0 R/PageLabels<</Nums[0<</S/r>>1<</S/D>>]>>>>".to_string(),
        "<</Type/Pages/Kids[3 0 R 4 0 R 5 0 R]/Count 3/MediaBox[0 0 300 400]/Resources<</Font<</F 6 0 R>>>>>>".to_string(),
        "<</Type/Page/Parent 2 0 R/Contents 7 0 R/Annots[
           <</Subtype/Link/Rect[10 10 110 30]/Dest[4 0 R/XYZ 0 350 0]>>
           <</Subtype/Link/Rect[10 40 110 60]/A<</S/URI/URI(https://ejemplo.org/a?b=1)>>>>
           <</Subtype/Link/Rect[10 70 110 90]/A<</S/URI/URI(javascript:alert\\(1\\))>>>>]>>"
            .to_string(),
        "<</Type/Page/Parent 2 0 R/Contents 8 0 R>>".to_string(),
        "<</Type/Page/Parent 2 0 R/Contents 8 0 R/MediaBox[0 0 400 300]/Rotate 90>>".to_string(),
        "<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>".to_string(),
        stream("1 0 0 rg 20 300 200 60 re f 0 g BT /F 18 Tf 20 200 Td (Hola, <mundo> & \\\"t\\372\\\") Tj ET"),
        stream("0 0 1 RG 3 w 5 5 m 280 380 l S BT /F 18 Tf 20 200 Td (El mundo entero) Tj 0 -30 Td (y otro Mundo) Tj ET"),
        "<</First 10 0 R/Last 10 0 R/Count 1>>".to_string(),
        "<</Title(Cap\\355tulo)/Parent 9 0 R/Dest[4 0 R/Fit]>>".to_string(),
    ];
    let mut pdf = "%PDF-1.7\n".to_string();
    for (i, o) in objects.iter().enumerate() {
        pdf.push_str(&format!("{} 0 obj{o}endobj\n", i + 1));
    }
    pdf + "trailer<</Root 1 0 R>>\n%%EOF"
}

struct Server {
    host: String,
    base: String,
    file: PathBuf,
    ended: mpsc::Receiver<()>,
}

struct Reply {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
}

impl Server {
    fn start(name: &str, pdf: &str) -> Server {
        let file = std::env::temp_dir().join(format!("h1view-{}-{name}.pdf", std::process::id()));
        std::fs::write(&file, pdf).unwrap();
        let viewer = Viewer::start(&Options { path: file.clone(), port: 0, password: None }).unwrap();
        let url = viewer.url();
        let (host, base) = url.strip_prefix("http://").unwrap().split_once('/').unwrap();
        let (tell, ended) = mpsc::channel();
        std::thread::spawn(move || {
            viewer.run();
            let _ = tell.send(());
        });
        Server { host: host.to_string(), base: format!("/{}", base.trim_end_matches('/')), file, ended }
    }

    fn connect(&self) -> TcpStream {
        let s = TcpStream::connect(&self.host).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        s
    }

    fn get(&self, what: &str) -> Reply {
        exchange(&mut self.connect(), &format!("GET {}{what} HTTP/1.1\r\nHost: {}\r\n\r\n", self.base, self.host))
    }

    fn post(&self, what: &str, body: &str) -> Reply {
        let head = format!("POST {}{what} HTTP/1.1\r\nHost: {}\r\nOrigin: http://{}\r\n", self.base, self.host, self.host);
        exchange(&mut self.connect(), &format!("{head}Content-Length: {}\r\n\r\n{body}", body.len()))
    }

    /// The pixels of a tile: width, height and RGB from the top down.
    fn tile(&self, query: &str) -> (usize, usize, Vec<u8>) {
        let r = self.get(&format!("/losa?{query}"));
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        assert!(r.head.contains("image/bmp"));
        let int = |at: usize| i32::from_le_bytes(r.body[at..at + 4].try_into().unwrap());
        assert_eq!(&r.body[..2], b"BM");
        let (start, w, h) = (int(10) as usize, int(18) as usize, -int(22));
        let h = usize::try_from(h).expect("rows go from the top down");
        let row = (3 * w).next_multiple_of(4);
        let mut rgb = Vec::new();
        for y in 0..h {
            for p in r.body[start + y * row..][..3 * w].chunks(3) {
                rgb.extend([p[2], p[1], p[0]]);
            }
        }
        (w, h, rgb)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

/// Sends one request and reads its answer, leaving the connection ready for the next.
fn exchange(s: &mut TcpStream, request: &str) -> Reply {
    s.write_all(request.as_bytes()).unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut b = [0];
        s.read_exact(&mut b).unwrap();
        head.push(b[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let length = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).map_or(0, |n| n.parse().unwrap());
    let mut body = vec![0; length];
    s.read_exact(&mut body).unwrap();
    Reply { status: head.split(' ').nth(1).unwrap().parse().unwrap(), head, body }
}

#[test]
fn only_for_whoever_has_the_address() {
    let s = Server::start("address", &book());
    assert!(s.host.starts_with("127.0.0.1:"));
    let page = s.get("/");
    assert_eq!(page.status, 200);
    assert!(page.head.contains("Content-Security-Policy: default-src 'none'"));
    assert!(page.text().contains("visor.js"));
    // Whose the program is, as `NOTICE` says it.
    assert!(page.text().contains("H1st0ry PDF, de felipe9962"));

    let port = s.host.rsplit(':').next().unwrap();
    let ask = |path: &str, headers: &str| exchange(&mut s.connect(), &format!("GET {path} HTTP/1.1\r\n{headers}\r\n")).status;
    let host = format!("Host: {}\r\n", s.host);
    let documento = format!("{}/documento", s.base);
    assert_eq!(ask(&documento, &host), 200);
    assert_eq!(ask(&documento, &format!("Host: localhost:{port}\r\n")), 200);
    assert_eq!(ask(&documento, &format!("Host: malo.example:{port}\r\n")), 403);
    assert_eq!(ask(&documento, "Host: 127.0.0.1\r\n"), 403);
    assert_eq!(ask(&documento, ""), 403);
    assert_eq!(ask(&documento, &format!("{host}Origin: http://malo.example\r\n")), 403);
    assert_eq!(ask(&documento, &format!("{host}Origin: null\r\n")), 403);
    let mut wrong = s.base.clone().into_bytes();
    wrong[1] = if wrong[1] == b'0' { b'1' } else { b'0' };
    let wrong = String::from_utf8(wrong).unwrap();
    for path in ["/", "/documento", "/losa", &wrong, &format!("{wrong}/documento"), &s.base[..s.base.len() - 1]] {
        assert_eq!(ask(path, &host), 404, "{path}");
    }
    for path in ["/../../../etc/passwd", "/%2e%2e/Cargo.toml", "/nada", "/losa", "/losa?p=0&lado=99999999&x=0&y=0", "/pagina?p=-1"] {
        let status = ask(&format!("{}{path}", s.base), &host);
        assert!(status == 404 || status == 500, "{path}: {status}");
    }
}

#[test]
fn describes_the_document() {
    let s = Server::start("describe", &book());
    let d = s.get("/documento?pestana=a");
    let text = d.text();
    // The third page is turned: 400 × 300 on its side.
    assert!(text.contains("\"paginas\":[[300.0000,400.0000,3]]"), "{text}");
    assert!(text.contains("\"etiquetas\":[\"i\",\"1\",\"2\"]"), "{text}");
    assert!(text.contains("\"indice\":true"), "{text}");
    assert_eq!(s.get("/indice").text(), "[[\"Capítulo\",[1,null,null],null,true,[]]]");

    let layer = s.get("/pagina?p=0");
    let text = layer.text();
    assert!(text.contains("\"Hola,\"") && text.contains("\\\"tú\\\""), "{text}");
    assert!(text.contains("[10,370,100,20,[1,0,50],null]"), "{text}");
    assert!(text.contains("\"https://ejemplo.org/a?b=1\""), "{text}");
    assert!(!text.contains("javascript"), "{text}");
    assert_eq!(s.get("/texto").text().matches("El mundo entero").count(), 2);
}

#[test]
fn finds_text() {
    let s = Server::start("search", &book());
    let mut from = Some(0);
    let mut pages = Vec::new();
    while let Some(n) = from {
        let r = s.get(&format!("/buscar?q=mundo&desde={n}"));
        let text = r.text().to_string();
        let (hits, next) = text.rsplit_once("],\"sigue\":").unwrap();
        pages.extend(hits.match_indices(",[0,").chain(hits.match_indices(",[90,")).map(|(i, _)| hits.as_bytes()[i - 1]));
        from = next.trim_end_matches('}').parse().ok();
    }
    assert_eq!(pages, b"01122");
    let found = |q: &str| s.get(&format!("/buscar?desde=1&{q}")).text().matches(",[").count();
    assert!(found("q=Mundo&mayusculas=1") < found("q=Mundo"));
    assert_eq!(s.get("/buscar?q=&desde=0").text(), "{\"hallados\":[],\"sigue\":null}");
    assert_eq!(s.get("/buscar?q=%FF%00%&desde=2").status, 400);
}

#[test]
fn tiles_make_up_the_page() {
    let pdf = book();
    let s = Server::start("tiles", &pdf);
    let mut r = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    for page in 0..3 {
        let whole = r.render(page, 1300, None).unwrap();
        let mut covered = 0;
        for y in 0..whole.height.div_ceil(512) {
            for x in 0..whole.width.div_ceil(512) {
                let (w, h, rgb) = s.tile(&format!("p={page}&lado=1300&x={x}&y={y}"));
                assert_eq!((w, h), ((whole.width - 512 * x).min(512), (whole.height - 512 * y).min(512)));
                for row in 0..h {
                    let at = 3 * ((512 * y + row) * whole.width + 512 * x);
                    assert!(rgb[3 * w * row..][..3 * w] == whole.rgb[at..][..3 * w], "page {page}, tile {x}, {y}, row {row}");
                }
                covered += w * h;
            }
        }
        assert_eq!(covered, whole.width * whole.height);
    }
    assert_ne!(s.get("/losa?p=0&lado=1300&x=9&y=0").status, 200);
    assert_ne!(s.get("/losa?p=3&lado=1300&x=0&y=0").status, 200);
}

#[test]
fn answers_in_a_row_on_one_connection() {
    let s = Server::start("keep", &book());
    let mut c = s.connect();
    let host = format!("HTTP/1.1\r\nHost: {}\r\n", s.host);
    for _ in 0..3 {
        assert_eq!(exchange(&mut c, &format!("GET {}/pagina?p=1 {host}\r\n", s.base)).status, 200);
        assert_eq!(exchange(&mut c, &format!("GET {}/nada {host}\r\n", s.base)).status, 404);
    }
    let mut c = s.connect();
    assert_eq!(exchange(&mut c, "esto no es HTTP\r\n\r\n").status, 400);
    assert_eq!(c.read(&mut [0; 16]).unwrap(), 0);
}

#[test]
fn asks_for_the_password() {
    let s = Server::start("password", ENCRYPTED);
    let locked = s.get("/documento?pestana=a");
    assert_eq!(locked.status, 423);
    assert!(locked.text().starts_with("{\"nombre\":\"h1view-"));
    assert_eq!(s.get("/losa?p=0&lado=100&x=0&y=0").status, 423);
    assert_eq!(s.post("/clave", "adiós").status, 403);
    assert_eq!(s.get("/documento").status, 423);
    assert_eq!(s.post("/clave", "hola").status, 204);
    assert!(s.get("/documento").text().contains("[\"Título\",\"Secreto\"]"));
    assert_eq!(s.tile("p=0&lado=100&x=0&y=0").0, 100);

    let options = |password: &str| Options { path: s.file.clone(), port: 0, password: Some(password.into()) };
    assert!(Viewer::start(&options("hola")).is_ok());
    assert!(Viewer::start(&options("no")).is_err_and(|e| Document::is_password_error(&e)));
}

#[test]
fn ends_when_the_last_tab_does() {
    let s = Server::start("bye", &book());
    s.get("/documento?pestana=a");
    s.get("/documento?pestana=b");
    assert_eq!(s.post("/adios?pestana=a", "").status, 204);
    assert!(s.ended.recv_timeout(Duration::from_secs(4)).is_err(), "one tab is still open");
    // Reloading says goodbye and comes straight back.
    s.post("/adios?pestana=b", "");
    s.get("/documento?pestana=c");
    assert!(s.ended.recv_timeout(Duration::from_secs(4)).is_err(), "it was reloaded");
    s.post("/adios?pestana=c", "");
    assert!(s.ended.recv_timeout(Duration::from_secs(20)).is_ok());
    assert!(TcpStream::connect(&s.host).is_err());
}

#[test]
fn notices_that_the_browser_is_gone() {
    let s = Server::start("line", &book());
    s.get("/documento?pestana=a");
    let mut line = s.connect();
    write!(line, "GET {}/linea HTTP/1.1\r\nHost: {}\r\n\r\n", s.base, s.host).unwrap();
    let mut start = [0; 512];
    let n = line.read(&mut start).unwrap();
    let start = String::from_utf8_lossy(&start[..n]);
    assert!(start.contains("text/event-stream") && !start.contains("Content-Length"), "{start}");
    // The line alone does not keep it once the tab has said goodbye.
    s.post("/adios?pestana=a", "");
    assert!(s.ended.recv_timeout(Duration::from_secs(20)).is_ok());

    let s = Server::start("cut", &book());
    s.get("/documento?pestana=a");
    let mut line = s.connect();
    write!(line, "GET {}/linea HTTP/1.1\r\nHost: {}\r\n\r\n", s.base, s.host).unwrap();
    line.read_exact(&mut [0; 16]).unwrap();
    drop(line);
    // Whoever comes back finds the document there, and the tab that was lost does not count.
    assert!(s.ended.recv_timeout(Duration::from_secs(5)).is_err());
    assert_eq!(s.get("/documento?pestana=b").status, 200);
    s.post("/adios?pestana=b", "");
    assert!(s.ended.recv_timeout(Duration::from_secs(20)).is_ok());
}
