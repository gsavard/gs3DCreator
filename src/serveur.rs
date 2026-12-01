//! Interface web locale (API JSON + fichiers statiques intégrés au binaire).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path as Chemin, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::couleur::{self, Peinture};
use crate::ia::{self, Fournisseur};
use crate::maillage::{self as ml, Maillage};
use crate::moteur::{self as mo, Config, Coupe, Reperes};

pub const APP: &str = "gs3dcreator";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(RustEmbed)]
#[folder = "web/"]
struct Statique;

struct Session {
    source: PathBuf,
    nom: String,
    dossier: PathBuf,
    tm: Option<Arc<Maillage>>,
    rep: Option<Reperes>,
}

/// Modèle ouvert dans l'onglet Colorier.
struct SessionCouleur {
    nom: String,
    dossier: PathBuf,
    tm: Arc<Maillage>,
    rgb_source: Option<Arc<Vec<[u8; 3]>>>,
    image_ref: Option<(Vec<u8>, String)>,
}

#[derive(Clone)]
struct Etat {
    travail: PathBuf,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    couleurs: Arc<Mutex<HashMap<String, SessionCouleur>>>,
    taches: ia::Taches,
}

struct Erreur(StatusCode, String);

impl IntoResponse for Erreur {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "detail": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for Erreur {
    fn from(e: anyhow::Error) -> Self {
        Erreur(StatusCode::UNPROCESSABLE_ENTITY, e.to_string())
    }
}

type Rep<T> = Result<T, Erreur>;

fn introuvable() -> Erreur {
    Erreur(
        StatusCode::NOT_FOUND,
        "Modèle introuvable. Téléverse-le de nouveau.".into(),
    )
}

pub fn routeur() -> Router {
    let travail = std::env::temp_dir().join(APP);
    let _ = std::fs::create_dir_all(&travail);
    let etat = Etat {
        travail,
        sessions: Arc::new(Mutex::new(HashMap::new())),
        couleurs: Arc::new(Mutex::new(HashMap::new())),
        taches: Arc::new(Mutex::new(HashMap::new())),
    };
    Router::new()
        .route("/api/sante", get(sante))
        .route("/api/modeles", post(televerser))
        .route("/api/modeles/{sid}/preparer", post(preparer))
        .route("/api/modeles/{sid}/decouper", post(decouper))
        .route("/api/modeles/{sid}/fichier/{nom}", get(fichier))
        .route("/api/modeles/{sid}/resultat/{nom}", get(resultat))
        .route("/api/couleur", post(couleur_ouvrir))
        .route("/api/couleur/depuis-image/{id}", post(couleur_depuis_image))
        .route("/api/couleur/{sid}/maillage", get(couleur_maillage))
        .route("/api/couleur/{sid}/quantifier", post(couleur_quantifier))
        .route("/api/couleur/{sid}/nettoyer", post(couleur_nettoyer))
        .route("/api/couleur/{sid}/proposer", post(couleur_proposer))
        .route("/api/couleur/{sid}/exporter", post(couleur_exporter))
        .route("/api/couleur/{sid}/fichier/{nom}", get(couleur_fichier))
        .route("/api/fournisseurs", get(fournisseurs).post(enregistrer_fournisseur))
        .route("/api/fournisseurs/{id}", delete(supprimer_fournisseur))
        .route("/api/fournisseurs/{id}/tester", post(tester_fournisseur))
        .route("/api/images/analyser", post(analyser_image))
        .route("/api/images", get(lister_generations).post(generer_image))
        .route("/api/images/{id}", get(etat_generation))
        .route("/api/images/{id}/fichier/{nom}", get(fichier_generation))
        .fallback(statique)
        .layer(DefaultBodyLimit::max(1024 * 1024 * 1024))
        .with_state(etat)
}

async fn sante() -> Json<Value> {
    Json(json!({ "app": APP, "version": VERSION }))
}

async fn televerser(State(e): State<Etat>, mut mp: Multipart) -> Rep<Json<Value>> {
    while let Some(champ) = mp
        .next_field()
        .await
        .map_err(|x| Erreur(StatusCode::BAD_REQUEST, format!("Envoi invalide : {x}")))?
    {
        if champ.name() != Some("fichier") {
            continue;
        }
        let nom_fichier = champ.file_name().unwrap_or("").to_string();
        let ext = ml::extension(Path::new(&nom_fichier));
        if !ml::FORMATS.contains(&ext.as_str()) {
            let e = if ext.is_empty() {
                "inconnu".to_string()
            } else {
                format!(".{ext}")
            };
            return Err(Erreur(
                StatusCode::BAD_REQUEST,
                format!("Format {e} non pris en charge. Utilise STL, OBJ ou GLB."),
            ));
        }
        let donnees = champ
            .bytes()
            .await
            .map_err(|x| Erreur(StatusCode::BAD_REQUEST, format!("Envoi interrompu : {x}")))?;
        let sid = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let dossier = e.travail.join(&sid);
        std::fs::create_dir_all(&dossier).map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))?;
        let source = dossier.join(format!("source.{ext}"));
        std::fs::write(&source, &donnees).map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))?;
        let nom = Path::new(&nom_fichier)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "modele".into());
        e.sessions.lock().unwrap().insert(
            sid.clone(),
            Session {
                source,
                nom: nom.clone(),
                dossier,
                tm: None,
                rep: None,
            },
        );
        return Ok(Json(json!({ "id": sid, "nom": nom })));
    }
    Err(Erreur(StatusCode::BAD_REQUEST, "Aucun fichier reçu.".into()))
}

#[derive(Deserialize)]
struct Preparation {
    #[serde(default = "auto")]
    axe: String,
    #[serde(default = "cent_cinquante")]
    hauteur: f64,
}
fn auto() -> String {
    "auto".into()
}
fn cent_cinquante() -> f64 {
    150.0
}

async fn preparer(State(e): State<Etat>, Chemin(sid): Chemin<String>, Json(p): Json<Preparation>) -> Rep<Json<Value>> {
    let (source, dossier) = {
        let s = e.sessions.lock().unwrap();
        let s = s.get(&sid).ok_or_else(introuvable)?;
        (s.source.clone(), s.dossier.clone())
    };
    let calc = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let (tm, axe) = mo::charger(&source, &p.axe, Some(p.hauteur))?;
        let e = tm.etendue();
        let rep = mo::reperes(&ml::vers_manifold(&tm)?, e[2])?;
        ml::ecrire_glb(&[("modele".to_string(), tm.clone())], &dossier.join("modele.glb"))?;
        Ok((tm, axe, rep))
    })
    .await
    .map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))?;
    let (tm, axe, rep) = calc?;
    let e3 = tm.etendue();
    let coupes: serde_json::Map<String, Value> = mo::GABARITS
        .iter()
        .map(|g| {
            (
                g.cle.to_string(),
                serde_json::to_value(mo::coupes_defaut(&rep, g)).unwrap(),
            )
        })
        .collect();
    let reponse = json!({
        "axe": axe,
        "triangles": tm.faces.len(),
        "dims": e3.map(|v| (v * 10.0).round() / 10.0),
        "reperes": rep,
        "coupes": coupes,
        "apercu": format!("/api/modeles/{sid}/fichier/modele.glb"),
    });
    let mut s = e.sessions.lock().unwrap();
    let s = s.get_mut(&sid).ok_or_else(introuvable)?;
    s.tm = Some(Arc::new(tm));
    s.rep = Some(rep);
    Ok(Json(reponse))
}

#[derive(Deserialize)]
struct Decoupe {
    coupes: Vec<Coupe>,
    #[serde(default = "rotule")]
    connecteur: String,
    #[serde(default = "deux_cinq")]
    rayon: f64,
    #[serde(default = "zero_deux")]
    jeu: f64,
    #[serde(default = "six")]
    profondeur: f64,
    #[serde(default = "volume")]
    volume: [f64; 3],
}
fn rotule() -> String {
    "rotule".into()
}
fn deux_cinq() -> f64 {
    2.5
}
fn zero_deux() -> f64 {
    0.2
}
fn six() -> f64 {
    6.0
}
fn volume() -> [f64; 3] {
    [250.0; 3]
}

async fn decouper(State(e): State<Etat>, Chemin(sid): Chemin<String>, Json(d): Json<Decoupe>) -> Rep<Json<Value>> {
    let (tm, nom, dossier) = {
        let s = e.sessions.lock().unwrap();
        let s = s.get(&sid).ok_or_else(introuvable)?;
        let tm =
            s.tm.clone()
                .ok_or_else(|| Erreur(StatusCode::CONFLICT, "Prépare le modèle avant de le découper.".into()))?;
        (tm, s.nom.clone(), s.dossier.clone())
    };
    if d.coupes.is_empty() {
        return Err(Erreur(StatusCode::BAD_REQUEST, "Ajoute au moins une coupe.".into()));
    }
    if !["rotule", "goujon", "tenon", "aucun"].contains(&d.connecteur.as_str()) {
        return Err(Erreur(StatusCode::BAD_REQUEST, "Connecteur inconnu.".into()));
    }
    let cfg = Config {
        connecteur: d.connecteur.clone(),
        rayon: d.rayon.clamp(0.5, 20.0),
        jeu: d.jeu.clamp(0.0, 2.0),
        profondeur: d.profondeur.clamp(1.0, 50.0),
        volume: d.volume,
        ..Config::default()
    };
    let nom2 = nom.clone();
    let coupes = d.coupes.clone();
    let calc = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let res = mo::decouper(&tm, &coupes, &cfg)?;
        let (infos, zp) = mo::exporter(&res, &cfg, &dossier.join("resultat"), &nom2)?;
        Ok((res.goujons.len(), res.avertissements, infos, zp))
    })
    .await
    .map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))?;
    let (ngoujons, avert, infos, zp) = calc?;
    let zip_nom = zp.file_name().unwrap().to_string_lossy().to_string();
    Ok(Json(json!({
        "pieces": infos,
        "goujons": ngoujons,
        "type_connecteur": d.connecteur,
        "avertissements": avert,
        "apercu": format!("/api/modeles/{sid}/resultat/apercu.glb"),
        "zip": format!("/api/modeles/{sid}/resultat/{}", url_composant(&zip_nom)),
        "mf": format!("/api/modeles/{sid}/resultat/{}", url_composant(&format!("{nom}.3mf"))),
    })))
}

fn url_composant(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn envoyer(chemin: PathBuf) -> Rep<Response> {
    let donnees = std::fs::read(&chemin).map_err(|_| Erreur(StatusCode::NOT_FOUND, "Fichier introuvable.".into()))?;
    let nom = chemin.file_name().unwrap().to_string_lossy().to_string();
    let mime = mime_guess::from_path(&chemin).first_or_octet_stream();
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename*=UTF-8''{}", url_composant(&nom)),
        )
        .body(Body::from(donnees))
        .unwrap())
}

fn nom_sur(nom: &str) -> String {
    Path::new(nom)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

async fn fichier(State(e): State<Etat>, Chemin((sid, nom)): Chemin<(String, String)>) -> Rep<Response> {
    let d = e
        .sessions
        .lock()
        .unwrap()
        .get(&sid)
        .map(|s| s.dossier.clone())
        .ok_or_else(introuvable)?;
    envoyer(d.join(nom_sur(&nom)))
}

async fn resultat(State(e): State<Etat>, Chemin((sid, nom)): Chemin<(String, String)>) -> Rep<Response> {
    let d = e
        .sessions
        .lock()
        .unwrap()
        .get(&sid)
        .map(|s| s.dossier.clone())
        .ok_or_else(introuvable)?;
    envoyer(d.join("resultat").join(nom_sur(&nom)))
}

// ------------------------------------------------------------------ image → 3D

async fn fournisseurs() -> Json<Value> {
    let liste: Vec<Value> = ia::lire_config().iter().map(Fournisseur::public).collect();
    Json(json!({ "fournisseurs": liste, "types": ia::TYPES }))
}

async fn enregistrer_fournisseur(Json(f): Json<Fournisseur>) -> Rep<Json<Value>> {
    Ok(Json(ia::enregistrer(f)?.public()))
}

async fn supprimer_fournisseur(Chemin(id): Chemin<String>) -> Rep<Json<Value>> {
    ia::supprimer(&id).map_err(|e| Erreur(StatusCode::NOT_FOUND, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

async fn tester_fournisseur(Chemin(id): Chemin<String>) -> Rep<Json<Value>> {
    let f = ia::trouver(&id).map_err(|e| Erreur(StatusCode::NOT_FOUND, e.to_string()))?;
    let (message, modeles) = ia::tester(&f)
        .await
        .map_err(|e| Erreur(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(json!({ "message": message, "modeles": modeles })))
}

const IMAGES: &[&str] = &["png", "jpg", "jpeg", "webp"];
const IMAGE_MAX: usize = 20 * 1024 * 1024;

/// Lit un formulaire : l'image (champ « image ») et les autres champs texte.
async fn lire_formulaire(mut mp: Multipart) -> Rep<(Vec<u8>, String, String, HashMap<String, String>)> {
    let mut image = None;
    let mut champs = HashMap::new();
    while let Some(champ) = mp
        .next_field()
        .await
        .map_err(|x| Erreur(StatusCode::BAD_REQUEST, format!("Envoi invalide : {x}")))?
    {
        let nom = champ.name().unwrap_or("").to_string();
        if nom == "image" {
            let fichier = champ.file_name().unwrap_or("image.png").to_string();
            let ext = ml::extension(Path::new(&fichier));
            if !IMAGES.contains(&ext.as_str()) {
                return Err(Erreur(
                    StatusCode::BAD_REQUEST,
                    "Image PNG, JPG ou WEBP seulement.".into(),
                ));
            }
            let mime = mime_guess::from_ext(&ext).first_or_octet_stream().to_string();
            let o = champ
                .bytes()
                .await
                .map_err(|x| Erreur(StatusCode::BAD_REQUEST, format!("Envoi interrompu : {x}")))?;
            if o.len() > IMAGE_MAX {
                return Err(Erreur(
                    StatusCode::BAD_REQUEST,
                    "Image trop lourde (20 Mo maximum).".into(),
                ));
            }
            image = Some((o.to_vec(), mime, fichier));
        } else {
            champs.insert(nom, champ.text().await.unwrap_or_default());
        }
    }
    let (o, mime, fichier) = image.ok_or_else(|| Erreur(StatusCode::BAD_REQUEST, "Aucune image reçue.".into()))?;
    Ok((o, mime, fichier, champs))
}

fn fournisseur_choisi(champs: &HashMap<String, String>) -> Rep<Fournisseur> {
    let id = champs.get("fournisseur").map(String::as_str).unwrap_or("");
    ia::trouver(id).map_err(|e| Erreur(StatusCode::BAD_REQUEST, e.to_string()))
}

async fn analyser_image(mp: Multipart) -> Rep<Json<Value>> {
    let (image, mime, _, champs) = lire_formulaire(mp).await?;
    let f = fournisseur_choisi(&champs)?;
    let question = champs.get("question").cloned().unwrap_or_default();
    let texte = ia::analyser(&f, &image, &mime, &question)
        .await
        .map_err(|e| Erreur(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(json!({ "texte": texte, "modele": f.modele })))
}

async fn generer_image(State(e): State<Etat>, mp: Multipart) -> Rep<Json<Value>> {
    let (image, mime, fichier, champs) = lire_formulaire(mp).await?;
    let f = fournisseur_choisi(&champs)?;
    if f.famille() != "image3d" {
        return Err(Erreur(
            StatusCode::BAD_REQUEST,
            format!(
                "« {} » est un modèle de langage : il ne produit pas de maillage. Choisis un serveur image→3D.",
                f.nom
            ),
        ));
    }
    let options: ia::Options = match champs.get("options") {
        Some(s) if !s.is_empty() => {
            serde_json::from_str(s).map_err(|x| Erreur(StatusCode::BAD_REQUEST, format!("Options invalides : {x}")))?
        }
        _ => ia::Options::default(),
    };
    let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    let dossier = e.travail.join(format!("img-{id}"));
    std::fs::create_dir_all(&dossier).map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))?;
    let ext = ml::extension(Path::new(&fichier));
    let _ = std::fs::write(dossier.join(format!("image.{ext}")), &image);
    let nom = Path::new(&fichier)
        .file_stem()
        .map(|s| {
            s.to_string_lossy()
                .replace(|c: char| !c.is_alphanumeric() && c != '-' && c != '_', "_")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "modele".into());
    let tache = ia::Tache {
        id: id.clone(),
        nom,
        fournisseur: f.nom.clone(),
        etat: "attente".into(),
        message: "En file d'attente…".into(),
        debut: Some(std::time::Instant::now()),
        duree: 0.0,
        resultat: None,
        dossier,
    };
    e.taches.lock().unwrap().insert(id.clone(), tache);
    ia::lancer(e.taches.clone(), id.clone(), f, image, mime, fichier, options);
    Ok(Json(json!({ "id": id })))
}

fn vue_tache(t: &ia::Tache) -> Value {
    let mut v = serde_json::to_value(t).unwrap();
    if let Some(d) = t.debut
        && !["termine", "erreur"].contains(&t.etat.as_str())
    {
        v["duree"] = json!((d.elapsed().as_secs_f64() * 10.0).round() / 10.0);
    }
    if let Some(r) = &t.resultat {
        let base = format!("/api/images/{}/fichier", t.id);
        v["apercu"] = json!(format!("{base}/apercu.glb"));
        v["stl"] = json!(format!("{base}/{}", url_composant(r["stl"].as_str().unwrap_or(""))));
    }
    let ext = ["png", "jpg", "jpeg", "webp"]
        .iter()
        .find(|x| t.dossier.join(format!("image.{x}")).exists());
    if let Some(x) = ext {
        v["image"] = json!(format!("/api/images/{}/fichier/image.{x}", t.id));
    }
    v
}

async fn etat_generation(State(e): State<Etat>, Chemin(id): Chemin<String>) -> Rep<Json<Value>> {
    let t = e.taches.lock().unwrap();
    let t = t
        .get(&id)
        .ok_or_else(|| Erreur(StatusCode::NOT_FOUND, "Génération introuvable.".into()))?;
    Ok(Json(vue_tache(t)))
}

async fn lister_generations(State(e): State<Etat>) -> Json<Value> {
    let t = e.taches.lock().unwrap();
    let mut l: Vec<&ia::Tache> = t.values().collect();
    l.sort_by_key(|x| std::cmp::Reverse(x.debut));
    Json(json!({ "generations": l.into_iter().map(vue_tache).collect::<Vec<_>>() }))
}

async fn fichier_generation(State(e): State<Etat>, Chemin((id, nom)): Chemin<(String, String)>) -> Rep<Response> {
    let d = e
        .taches
        .lock()
        .unwrap()
        .get(&id)
        .map(|t| t.dossier.clone())
        .ok_or_else(|| Erreur(StatusCode::NOT_FOUND, "Génération introuvable.".into()))?;
    envoyer(d.join(nom_sur(&nom)))
}

async fn statique(uri: Uri) -> Response {
    let mut chemin = uri.path().trim_start_matches('/').to_string();
    if chemin.is_empty() || chemin.ends_with('/') {
        chemin.push_str("index.html");
    }
    match Statique::get(&chemin) {
        Some(f) => {
            let mime = mime_guess::from_path(&chemin).first_or_octet_stream();
            ([(header::CONTENT_TYPE, mime.as_ref().to_string())], f.data.into_owned()).into_response()
        }
        None => (StatusCode::NOT_FOUND, "Introuvable").into_response(),
    }
}

// ---------------------------------------------------------------------- colorier
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;

/// Nom de fichier sans caractères problématiques.
fn nom_propre(nom: &str) -> String {
    let n: String = nom
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || "-_ ".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let n = n.trim().to_string();
    if n.is_empty() { "modele".into() } else { n }
}

fn reponse_modele_couleur(
    sid: &str,
    nom: &str,
    tm: &Maillage,
    peinture: &Peinture,
    source_couleur: &str,
    a_image_ref: bool,
) -> Value {
    let (lo, hi) = tm.bornes();
    let palette_hex: Vec<String> = peinture.palette.iter().map(|c| couleur::hex(*c)).collect();
    let filaments: Vec<String> = peinture
        .palette
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if i == 0 {
                "Base (non peint)".into()
            } else {
                couleur::filament_proche(*c).nom.to_string()
            }
        })
        .collect();
    json!({
        "id": sid,
        "nom": nom,
        "triangles": tm.faces.len(),
        "sommets": tm.sommets.len(),
        "dims": tm.etendue().map(|v| (v * 100.0).round() / 100.0),
        "min": lo,
        "max": hi,
        "palette": palette_hex,
        "filaments": filaments,
        "catalogue_pla": couleur::FILAMENTS_PLA,
        "faces": B64.encode(&peinture.faces),
        "colore": peinture.palette.len() > 1,
        "source_couleur": source_couleur,
        "a_image_ref": a_image_ref,
    })
}

async fn couleur_ouvrir(State(e): State<Etat>, mut mp: Multipart) -> Rep<Json<Value>> {
    while let Some(champ) = mp
        .next_field()
        .await
        .map_err(|x| Erreur(StatusCode::BAD_REQUEST, format!("Envoi invalide : {x}")))?
    {
        if champ.name() != Some("fichier") {
            continue;
        }
        let nom_fichier = champ.file_name().unwrap_or("").to_string();
        let ext = ml::extension(Path::new(&nom_fichier));
        if !ml::FORMATS.contains(&ext.as_str()) {
            return Err(Erreur(
                StatusCode::BAD_REQUEST,
                "Format non pris en charge. Utilise GLB, OBJ, STL ou 3MF (PLY et OFF fonctionnent aussi).".into(),
            ));
        }
        let donnees = champ
            .bytes()
            .await
            .map_err(|x| Erreur(StatusCode::BAD_REQUEST, format!("Envoi interrompu : {x}")))?;
        let sid = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let dossier = e.travail.join(format!("c{sid}"));
        std::fs::create_dir_all(&dossier).map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))?;
        let source = dossier.join(format!("source.{ext}"));
        std::fs::write(&source, &donnees).map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))?;
        let nom = nom_propre(
            &Path::new(&nom_fichier)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
        );
        let mc = tokio::task::spawn_blocking(move || couleur::charger_complet(&source, 6))
            .await
            .map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))??;
        let reponse = reponse_modele_couleur(&sid, &nom, &mc.tm, &mc.peinture, &mc.source_couleur, false);
        e.couleurs.lock().unwrap().insert(
            sid,
            SessionCouleur {
                nom,
                dossier,
                tm: Arc::new(mc.tm),
                rgb_source: mc.rgb_source.map(Arc::new),
                image_ref: None,
            },
        );
        return Ok(Json(reponse));
    }
    Err(Erreur(StatusCode::BAD_REQUEST, "Aucun fichier reçu.".into()))
}

/// Ouvre directement dans l'atelier Colorier un modèle généré par l'onglet « Image → 3D »
/// en conservant ses textures (GLB/OBJ/PLY brut) et son image source de référence.
async fn couleur_depuis_image(State(e): State<Etat>, Chemin(id): Chemin<String>) -> Rep<Json<Value>> {
    let (dossier_img, nom, resultat) = {
        let t = e.taches.lock().unwrap();
        let x = t
            .get(&id)
            .ok_or_else(|| Erreur(StatusCode::NOT_FOUND, "Génération introuvable.".into()))?;
        if x.etat != "termine" {
            return Err(Erreur(
                StatusCode::CONFLICT,
                "La génération 3D n'est pas encore terminée.".into(),
            ));
        }
        (x.dossier.clone(), nom_propre(&x.nom), x.resultat.clone())
    };

    let brut_nom = resultat
        .as_ref()
        .and_then(|r| r.get("brut"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let stl_nom = resultat
        .as_ref()
        .and_then(|r| r.get("stl"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let hauteur_cible = resultat
        .as_ref()
        .and_then(|r| r.get("dims"))
        .and_then(|d| d.get(2))
        .and_then(|v| v.as_f64())
        .unwrap_or(150.0);

    let chemin_modele = if !brut_nom.is_empty() && dossier_img.join(brut_nom).is_file() {
        dossier_img.join(brut_nom)
    } else if !stl_nom.is_empty() && dossier_img.join(stl_nom).is_file() {
        dossier_img.join(stl_nom)
    } else {
        return Err(Erreur(StatusCode::NOT_FOUND, "Fichier 3D généré introuvable.".into()));
    };

    // Chercher l'image de référence source dans le dossier de génération
    let mut image_ref: Option<(Vec<u8>, String)> = None;
    for ext in ["png", "jpg", "jpeg"] {
        let p = dossier_img.join(format!("image.{ext}"));
        if let Ok(octets) = std::fs::read(&p) {
            let mime = mime_guess::from_ext(ext).first_or_octet_stream().to_string();
            image_ref = Some((octets, mime));
            break;
        }
    }

    let sid = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    let dossier = e.travail.join(format!("c{sid}"));
    std::fs::create_dir_all(&dossier).map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))?;

    let img_clone = image_ref.as_ref().map(|(b, _)| b.clone());
    let mut mc = tokio::task::spawn_blocking(move || -> anyhow::Result<couleur::ModeleCouleur> {
        let mut mc = couleur::charger_complet(&chemin_modele, 6)?;
        // Aligner la hauteur sur celle demandée lors de la génération Image → 3D
        let h_act = mc.tm.etendue()[2];
        if hauteur_cible > 1.0 && h_act > 1e-4 && (h_act - hauteur_cible).abs() > 0.5 {
            mc.tm.mettre_a_echelle(hauteur_cible / h_act);
            let (lo, hi) = mc.tm.bornes();
            mc.tm.translater([-(lo[0] + hi[0]) / 2.0, -(lo[1] + hi[1]) / 2.0, -lo[2]]);
        }
        // Si le maillage brut n'avait pas de texture mais que l'image source est lisible, pré-colorier par projection !
        if mc.rgb_source.is_none()
            && let Some(ref octets_img) = img_clone
            && let Ok(prop) = couleur::projeter_image_reference(&mc.tm, octets_img, 4, false)
            && let Ok(dec) = B64.decode(prop.faces_b64.as_bytes())
            && dec.len() == mc.tm.faces.len()
        {
            let mut pal = vec![couleur::COULEUR_BASE];
            for h in &prop.palette {
                if let Some(rgb) = couleur::depuis_hex(h) {
                    pal.push(rgb);
                }
            }
            if pal.len() > 1 {
                mc.peinture = Peinture {
                    palette: pal,
                    faces: dec.into_iter().map(|c| c + 1).collect(),
                };
                mc.source_couleur = "image_ref".into();
            }
        }
        Ok(mc)
    })
    .await
    .map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))??;

    let a_img = image_ref.is_some();
    let reponse = reponse_modele_couleur(&sid, &nom, &mc.tm, &mc.peinture, &mc.source_couleur, a_img);
    e.couleurs.lock().unwrap().insert(
        sid,
        SessionCouleur {
            nom,
            dossier,
            tm: Arc::new(std::mem::take(&mut mc.tm)),
            rgb_source: mc.rgb_source.map(Arc::new),
            image_ref,
        },
    );
    Ok(Json(reponse))
}

/// Maillage en binaire : nombre de sommets (u32), nombre de triangles (u32),
/// positions (f32 × 3 × sommets), indices (u32 × 3 × triangles), petit-boutiste.
async fn couleur_maillage(State(e): State<Etat>, Chemin(sid): Chemin<String>) -> Rep<Response> {
    let tm = e
        .couleurs
        .lock()
        .unwrap()
        .get(&sid)
        .map(|s| s.tm.clone())
        .ok_or_else(introuvable)?;
    let mut o = Vec::with_capacity(8 + tm.sommets.len() * 12 + tm.faces.len() * 12);
    o.extend_from_slice(&(tm.sommets.len() as u32).to_le_bytes());
    o.extend_from_slice(&(tm.faces.len() as u32).to_le_bytes());
    for v in &tm.sommets {
        for c in v {
            o.extend_from_slice(&(*c as f32).to_le_bytes());
        }
    }
    for f in &tm.faces {
        for i in f {
            o.extend_from_slice(&i.to_le_bytes());
        }
    }
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(o))
        .unwrap())
}

#[derive(Deserialize)]
struct DemandeQuantifier {
    #[serde(default = "quatre_usize")]
    nb_couleurs: usize,
    #[serde(default)]
    accrocher_pla: bool,
    #[serde(default = "seuil_defaut")]
    seuil_pct: f64,
}

fn quatre_usize() -> usize {
    4
}
fn seuil_defaut() -> f64 {
    0.15
}

/// Re-quantifie un modèle texturé (ou doté d'une image de référence) en `nb_couleurs` bobines.
async fn couleur_quantifier(
    State(e): State<Etat>,
    Chemin(sid): Chemin<String>,
    Json(d): Json<DemandeQuantifier>,
) -> Rep<Json<Value>> {
    let (tm, rgb_opt, img_opt) = {
        let s = e.couleurs.lock().unwrap();
        let s = s.get(&sid).ok_or_else(introuvable)?;
        (
            s.tm.clone(),
            s.rgb_source.clone(),
            s.image_ref.as_ref().map(|(b, _)| b.clone()),
        )
    };
    let nb = d.nb_couleurs.clamp(2, 16);
    let ratio = (d.seuil_pct.clamp(0.0, 5.0)) / 100.0;
    let accrocher = d.accrocher_pla;

    let calc = tokio::task::spawn_blocking(move || -> anyhow::Result<Peinture> {
        if let Some(rgb) = rgb_opt {
            Ok(couleur::quantifier_en_peinture(&tm, &rgb, nb, accrocher, ratio))
        } else if let Some(octets) = img_opt {
            let prop = couleur::projeter_image_reference(&tm, &octets, nb, accrocher)?;
            let dec = B64.decode(prop.faces_b64.as_bytes())?;
            let mut pal = vec![couleur::COULEUR_BASE];
            for h in &prop.palette {
                if let Some(c) = couleur::depuis_hex(h) {
                    pal.push(c);
                }
            }
            Ok(Peinture {
                palette: pal,
                faces: dec.into_iter().map(|c| c + 1).collect(),
            })
        } else {
            anyhow::bail!("Ce modèle ne contient pas de texture ni d'image de référence : utilise « Générer les visuels » ou ajoute une image.")
        }
    })
    .await
    .map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))??;

    let palette_hex: Vec<String> = calc.palette.iter().map(|c| couleur::hex(*c)).collect();
    let filaments: Vec<String> = calc
        .palette
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if i == 0 {
                "Base (non peint)".into()
            } else {
                couleur::filament_proche(*c).nom.to_string()
            }
        })
        .collect();

    Ok(Json(json!({
        "palette": palette_hex,
        "filaments": filaments,
        "faces": B64.encode(&calc.faces),
    })))
}

#[derive(Deserialize)]
struct DemandeNettoyer {
    faces: String,
    #[serde(default = "seuil_defaut")]
    seuil_pct: f64,
}

/// Nettoie les micro-îlots isolés (anti-purge) sur la peinture actuelle.
async fn couleur_nettoyer(
    State(e): State<Etat>,
    Chemin(sid): Chemin<String>,
    Json(d): Json<DemandeNettoyer>,
) -> Rep<Json<Value>> {
    let tm = {
        let s = e.couleurs.lock().unwrap();
        let s = s.get(&sid).ok_or_else(introuvable)?;
        s.tm.clone()
    };
    let mut faces = B64
        .decode(d.faces.as_bytes())
        .map_err(|_| Erreur(StatusCode::BAD_REQUEST, "Couleurs des triangles illisibles.".into()))?;
    if faces.len() != tm.faces.len() {
        return Err(Erreur(
            StatusCode::BAD_REQUEST,
            "Le nombre de faces ne correspond pas au maillage.".into(),
        ));
    }
    let ratio = (d.seuil_pct.clamp(0.01, 5.0)) / 100.0;
    let (faces_propres, nb_suppr) = tokio::task::spawn_blocking(move || {
        let voisins = couleur::construire_voisins(&tm);
        let mut aires = Vec::with_capacity(tm.faces.len());
        let mut tot = 0.0f64;
        for f in &tm.faces {
            let a = ml::V3::from(tm.sommets[f[0] as usize]);
            let b = ml::V3::from(tm.sommets[f[1] as usize]);
            let c = ml::V3::from(tm.sommets[f[2] as usize]);
            let ar = 0.5 * (b - a).cross(&(c - a)).norm();
            aires.push(ar as f32);
            tot += ar;
        }
        let n = couleur::nettoyer_micro_ilots(&tm, &mut faces, &voisins, &aires, tot.max(1e-9), ratio);
        (faces, n)
    })
    .await
    .map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))?;

    Ok(Json(json!({
        "faces": B64.encode(&faces_propres),
        "ilots_supprimes": nb_suppr,
    })))
}

#[derive(Deserialize)]
struct DemandeProposition {
    #[serde(default)]
    couleurs: Vec<String>,
    #[serde(default = "quatre_usize")]
    nb_couleurs: usize,
    #[serde(default)]
    accrocher_pla: bool,
    #[serde(default)]
    image_b64: String,
    #[serde(default)]
    indice: String,
    #[serde(default)]
    fournisseur_llm: String,
}

fn decoder_data_url(s: &str) -> Option<(Vec<u8>, String)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((entete, corps)) = s.split_once("base64,") {
        let mime = entete
            .strip_prefix("data:")
            .and_then(|x| x.split(';').next())
            .filter(|m| !m.is_empty())
            .unwrap_or("image/png")
            .to_string();
        let octets = B64.decode(corps.trim()).ok()?;
        Some((octets, mime))
    } else {
        let octets = B64.decode(s).ok()?;
        Some((octets, "image/png".into()))
    }
}

async fn couleur_proposer(
    State(e): State<Etat>,
    Chemin(sid): Chemin<String>,
    Json(d): Json<DemandeProposition>,
) -> Rep<Json<Value>> {
    let nouv_img = decoder_data_url(&d.image_b64);
    let (tm, nom_modele, rgb_source, img_active) = {
        let mut s = e.couleurs.lock().unwrap();
        let sc = s.get_mut(&sid).ok_or_else(introuvable)?;
        if let Some(ref img) = nouv_img {
            sc.image_ref = Some(img.clone());
        }
        (
            sc.tm.clone(),
            sc.nom.clone(),
            sc.rgb_source.clone(),
            sc.image_ref.clone(),
        )
    };

    // 1. Si un fournisseur LLM est demandé, récupérer ses schémas de couleurs thématiques
    let schemas_ia = if !d.fournisseur_llm.trim().is_empty() {
        let f = ia::trouver(d.fournisseur_llm.trim())
            .map_err(|er| Erreur(StatusCode::BAD_REQUEST, er.to_string()))?;
        let img_ref_slice = img_active.as_ref().map(|(b, m)| (b.as_slice(), m.as_str()));
        let sc = ia::suggerer_couleurs_llm(&f, &nom_modele, &d.indice, d.nb_couleurs, img_ref_slice)
            .await
            .map_err(|er| Erreur(StatusCode::BAD_GATEWAY, er.to_string()))?;
        Some(sc)
    } else {
        None
    };

    let nb_cible = d.nb_couleurs.clamp(2, 12);
    let accrocher = d.accrocher_pla;
    let cols_user = d.couleurs.clone();

    let props = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<couleur::PropositionCouleur>> {
        let mut liste = Vec::new();

        // A. Projection directe si une image de référence (JPG/PNG) est disponible
        if let Some((ref octets_img, _)) = img_active
            && let Ok(p_img) = couleur::projeter_image_reference(&tm, octets_img, nb_cible, accrocher)
        {
            liste.push(p_img);
        }

        // B. Schémas générés par le LLM Vision / Thématique appliqués aux régions géométriques
        if let Some(schemas) = schemas_ia {
            let parties = couleur::segmenter_anatomie(&tm);
            for (idx, sc) in schemas.into_iter().take(3).enumerate() {
                let defaut = [0x8E, 0x92, 0x99];
                let table = [
                    (couleur::PartieAnatomique::Tete, couleur::depuis_hex(&sc.tete).unwrap_or(defaut)),
                    (couleur::PartieAnatomique::Peau, couleur::depuis_hex(&sc.peau).unwrap_or(defaut)),
                    (couleur::PartieAnatomique::Torse, couleur::depuis_hex(&sc.torse).unwrap_or(defaut)),
                    (couleur::PartieAnatomique::Bras, couleur::depuis_hex(&sc.bras).unwrap_or(defaut)),
                    (couleur::PartieAnatomique::Jambes, couleur::depuis_hex(&sc.jambes).unwrap_or(defaut)),
                    (couleur::PartieAnatomique::Base, couleur::depuis_hex(&sc.base).unwrap_or(defaut)),
                ];
                liste.push(couleur::construire_proposition_depuis_schema(
                    &parties,
                    &format!("ia_{idx}"),
                    &format!("IA · {}", sc.titre),
                    &sc.description,
                    &table,
                    accrocher,
                ));
            }
        }

        // C. Propositions issues de la texture 3D (GLB/OBJ) ou de la segmentation géométrique (STL)
        let mut base_props = couleur::generer_propositions_avancees(
            &tm,
            rgb_source.as_deref().map(|v| v.as_slice()),
            &cols_user,
            nb_cible,
            accrocher,
        )?;
        liste.append(&mut base_props);
        Ok(liste)
    })
    .await
    .map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))??;

    Ok(Json(json!({ "propositions": props })))
}

#[derive(Deserialize)]
struct ExportCouleur {
    palette: Vec<String>,
    /// Indice de palette de chaque triangle (octets), en base64.
    faces: String,
}

async fn couleur_exporter(
    State(e): State<Etat>,
    Chemin(sid): Chemin<String>,
    Json(d): Json<ExportCouleur>,
) -> Rep<Json<Value>> {
    let (tm, nom, dossier) = {
        let s = e.couleurs.lock().unwrap();
        let s = s.get(&sid).ok_or_else(introuvable)?;
        (s.tm.clone(), s.nom.clone(), s.dossier.join("export"))
    };
    let mauvais = |m: &str| Erreur(StatusCode::BAD_REQUEST, m.to_string());
    if d.palette.is_empty() || d.palette.len() > 255 {
        return Err(mauvais("Palette invalide."));
    }
    let palette = d
        .palette
        .iter()
        .map(|h| couleur::depuis_hex(h))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| mauvais("Couleur invalide dans la palette."))?;
    let faces = B64
        .decode(d.faces.as_bytes())
        .map_err(|_| mauvais("Couleurs des triangles illisibles."))?;
    let peinture = Peinture { palette, faces };
    let nom2 = nom.clone();
    let calc = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let _ = std::fs::remove_dir_all(&dossier);
        std::fs::create_dir_all(&dossier)?;
        // 3MF standard multi-matériaux (triangle par triangle)
        couleur::ecrire_3mf(&tm, &peinture, &nom2, &dossier.join(format!("{nom2}_couleur.3mf")))?;
        // 3MF multi-parties/multi-objets (recommandé pour Snapmaker / Anycubic Kobra)
        couleur::ecrire_3mf_multiparties(&tm, &peinture, &nom2, &dossier.join(format!("{nom2}_multiparties.3mf")))?;
        // ZIP de fichiers STL par couleur
        let (zp, infos) = couleur::ecrire_zip_stl(&tm, &peinture, &nom2, &dossier)?;
        Ok((zp, infos, tm.faces.len()))
    })
    .await
    .map_err(|x| Erreur(StatusCode::INTERNAL_SERVER_ERROR, x.to_string()))?;
    let (zp, infos, total) = calc?;
    let zip_nom = zp.file_name().unwrap().to_string_lossy().to_string();
    Ok(Json(json!({
        "mf": format!("/api/couleur/{sid}/fichier/{}", url_composant(&format!("{nom}_couleur.3mf"))),
        "mf_parties": format!("/api/couleur/{sid}/fichier/{}", url_composant(&format!("{nom}_multiparties.3mf"))),
        "zip": format!("/api/couleur/{sid}/fichier/{}", url_composant(&zip_nom)),
        "couleurs": infos.iter().map(|(c, n, f)| json!({
            "hex": couleur::hex(*c),
            "filament": couleur::filament_proche(*c).nom,
            "triangles": n,
            "pct": (*n as f64 * 1000.0 / total as f64).round() / 10.0,
            "fichier": f,
        })).collect::<Vec<_>>(),
    })))
}

async fn couleur_fichier(State(e): State<Etat>, Chemin((sid, nom)): Chemin<(String, String)>) -> Rep<Response> {
    let d = e
        .couleurs
        .lock()
        .unwrap()
        .get(&sid)
        .map(|s| s.dossier.clone())
        .ok_or_else(introuvable)?;
    envoyer(d.join("export").join(nom_sur(&nom)))
}
