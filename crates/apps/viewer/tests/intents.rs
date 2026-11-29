#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bande_intents::{Manifests, Owner, Refusal};
use bande_test_bus::SessionBus;
use bande_viewer::owner::{Desk, Identity, domain};
use zbus::blocking::Connection;

const WORKER: &str = env!("CARGO_BIN_EXE_bande-viewer");

struct WithoutWindows;

impl Desk for WithoutWindows {
    fn show(&self, _: PathBuf, _: Option<usize>, _: Option<String>) -> Result<(), Refusal> {
        Ok(())
    }

    fn changed(&self, _: Identity) {}
}

fn serve(bus: &SessionBus, owner: Owner, manifests: &Path) -> Connection {
    owner.write_manifest(manifests).unwrap();
    let connection = bus.connect().unwrap();
    let name = owner.bus();
    std::mem::forget(owner.serve(&connection).unwrap());
    connection.request_name(name).unwrap();
    connection
}

fn pdf(objects: &[String]) -> Vec<u8> {
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut table = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for (index, object) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
    }
    let start = bytes.len();
    bytes.extend_from_slice(table.as_bytes());
    let trailer = format!(
        "trailer << /Size {} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n",
        objects.len() + 1
    );
    bytes.extend_from_slice(trailer.as_bytes());
    bytes
}

fn pages(words: &[&str]) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        String::new(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut kids = Vec::new();
    for word in words {
        let content = format!("BT /F 18 Tf 20 150 Td ({word}) Tj ET");
        kids.push(format!("{} 0 R", objects.len() + 1));
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /Contents {} 0 R >>",
            objects.len() + 2
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
    }
    objects[1] = format!(
        "<< /Type /Pages /Kids [{}] /Count {} /MediaBox [0 0 300 200] /Resources << /Font << /F 3 0 R >> >> >>",
        kids.join(" "),
        words.len()
    );
    pdf(&objects)
}

fn form() -> Vec<u8> {
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] /DA (/Helv 0 Tf 0 g) /DR << /Font << /Helv 5 0 R >> >> >> >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 300 200] >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /Annots [4 0 R] /Resources << >> >>".to_owned(),
        "<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /Rect [20 100 220 120] /P 3 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_owned(),
    ])
}

fn text_of(path: &Path) -> String {
    bande_content::read_document(
        fs::File::open(path).unwrap(),
        bande_content::Reading::Document(bande_content::Importer::Pdf),
        1 << 16,
    )
    .unwrap()
    .text
    .split_whitespace()
    .collect()
}

#[test]
fn pages_are_gathered_into_a_new_pdf_and_a_form_is_filled_and_both_undone() {
    let home = tempfile::tempdir().unwrap();
    let at = |path: &str| home.path().join(path);
    for folder in ["Papers", "manifests", "runtime"] {
        fs::create_dir_all(at(folder)).unwrap();
    }
    fs::write(at("Papers/report.pdf"), pages(&["one", "two", "three"])).unwrap();
    fs::write(at("Papers/notes.pdf"), pages(&["four"])).unwrap();
    let blank = form();
    fs::write(at("Papers/form.pdf"), &blank).unwrap();
    // SAFETY: this is the only test in this program and nothing else runs yet, so no other
    // thread reads the environment while it is set.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("XDG_DATA_HOME", at("data"));
        std::env::set_var("XDG_STATE_HOME", at("state"));
        std::env::set_var("XDG_RUNTIME_DIR", at("runtime"));
        std::env::set_var("BANDE_INTENTS", at("manifests"));
        std::env::set_var("BANDE_PREVIEW_WORKER", WORKER);
    }
    let bus = SessionBus::start().unwrap();
    let _files = serve(&bus, bande_files_intents::owner(), &at("manifests"));
    let viewer = Owner::new("org.bande.Viewer", "/usr/bin/bande-viewer")
        .with(domain(Arc::new(WithoutWindows)));
    let _viewer = serve(&bus, viewer, &at("manifests"));
    let manifests = Manifests::read(&at("manifests"));
    let bande = |line: &str| {
        let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        bande_cli::run(&manifests, || Ok(bus.connect().unwrap()), &words)
    };
    let token = |name: &str| {
        let found = bande(&format!("files find --name {name}")).unwrap();
        found.split('\t').next().unwrap().to_owned()
    };
    let (report, notes, papers) = (token("report"), token("notes"), token("Papers"));

    bande(&format!(
        "documents create-from-pages {report} {notes} --pages 3 --pages 2:1 --pages 1-2 --rotations 90 --rotations 0 --rotations 0 --name Picked --within {papers}"
    ))
    .unwrap();
    assert_eq!(text_of(&at("Papers/Picked.pdf")), "threefouronetwo");
    let refused = bande(&format!(
        "documents create-from-pages {report} --pages 4 --name Bad --within {papers}"
    ))
    .unwrap_err();
    assert!(refused.contains("page 4"), "{refused}");

    let filled = token("form");
    bande(&format!(
        "documents update-form {filled} --names name --values Åsa"
    ))
    .unwrap();
    let now = fs::read(at("Papers/form.pdf")).unwrap();
    assert!(
        now.starts_with(&blank),
        "filling in keeps the earlier file inside"
    );
    assert!(text_of(&at("Papers/form.pdf")).contains("Åsa"));
    let refused = bande(&format!(
        "documents update-form {filled} --names nobody --values x"
    ))
    .unwrap_err();
    assert!(refused.contains("nobody"), "{refused}");

    bande("undo").unwrap();
    assert_eq!(fs::read(at("Papers/form.pdf")).unwrap(), blank);
    bande("undo").unwrap();
    assert!(!at("Papers/Picked.pdf").exists());
}
