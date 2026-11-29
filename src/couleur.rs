//! Coloriage des parties d'un modèle : lecture des couleurs d'un 3MF, export 3MF
//! multi-couleurs (un matériau par triangle) et STL séparés par couleur.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

use crate::maillage::{self as ml, Maillage};
use crate::moteur as mo;

/// Couleur des triangles non peints (indice 0 de la palette).
pub const COULEUR_BASE: [u8; 3] = [0xBD, 0xB8, 0xAE];

/// Couleur de chaque triangle, sous forme d'indices dans une palette.
#[derive(Clone, Debug)]
pub struct Peinture {
    pub palette: Vec<[u8; 3]>,
    pub faces: Vec<u8>,
}

impl Peinture {
    pub fn vierge(n: usize) -> Self {
        Peinture {
            palette: vec![COULEUR_BASE],
            faces: vec![0; n],
        }
    }
}

pub fn hex(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

/// « #RRGGBB » ou « #RRGGBBAA » (l'alpha est ignoré).
pub fn depuis_hex(s: &str) -> Option<[u8; 3]> {
    let s = s.trim().trim_start_matches('#');
    if !s.is_ascii() || (s.len() != 6 && s.len() != 8) {
        return None;
    }
    let v = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).ok();
    Some([v(0)?, v(2)?, v(4)?])
}

/// Charge un modèle (STL, OBJ, GLB, PLY, 3MF, OFF). Un 3MF coloré fournit sa palette.
pub fn charger(chemin: &Path) -> Result<(Maillage, Peinture)> {
    if ml::extension(chemin) == "3mf" {
        if let Some(r) = lire_3mf_couleurs(chemin)? {
            return Ok(r);
        }
    }
    let tm = ml::charger_fichier(chemin)?;
    let n = tm.faces.len();
    Ok((tm, Peinture::vierge(n)))
}

fn attribut(corps: &str, k: &str) -> Option<String> {
    for q in ['"', '\''] {
        let motif = format!(" {k}={q}");
        if let Some(i) = corps.find(&motif) {
            let reste = &corps[i + motif.len()..];
            if let Some(j) = reste.find(q) {
                return Some(reste[..j].trim().to_string());
            }
        }
    }
    None
}

/// Lit un 3MF avec matériaux de base (`basematerials`) ou groupes de couleurs
/// (extension Materials). Renvoie `None` si le fichier ne contient aucune couleur.
fn lire_3mf_couleurs(chemin: &Path) -> Result<Option<(Maillage, Peinture)>> {
    let mut zip = zip::ZipArchive::new(File::open(chemin)?).context("3MF illisible (zip)")?;
    let noms: Vec<String> = (0..zip.len())
        .filter_map(|i| {
            zip.by_index(i)
                .ok()
                .map(|f| f.name().map(|n| n.to_string()).unwrap_or_default())
        })
        .filter(|n| n.to_ascii_lowercase().ends_with(".model"))
        .collect();

    let mut tm = Maillage::default();
    let mut palette = vec![COULEUR_BASE];
    let mut connues: HashMap<[u8; 3], u8> = HashMap::from([(COULEUR_BASE, 0u8)]);
    let mut faces_c: Vec<u8> = Vec::new();

    for nom in noms {
        let mut xml = String::new();
        zip.by_name(&nom)?.read_to_string(&mut xml)?;
        let xml = xml.replace(['\n', '\r', '\t'], " ");

        // (identifiant du groupe, indice) → indice de palette
        let mut materiaux: HashMap<(u32, u32), u8> = HashMap::new();
        let mut groupe: Option<u32> = None;
        let mut idx_groupe = 0u32;
        let (mut obj_pid, mut obj_pindex) = (None::<u32>, 0u32);
        let mut part = Maillage::default();
        let mut part_c: Vec<u8> = Vec::new();

        let mut enregistrer = |c: [u8; 3], palette: &mut Vec<[u8; 3]>| -> u8 {
            if let Some(&i) = connues.get(&c) {
                return i;
            }
            if palette.len() >= 255 {
                return 0;
            }
            palette.push(c);
            let i = (palette.len() - 1) as u8;
            connues.insert(c, i);
            i
        };

        for balise in xml.split('<').skip(1) {
            let fin = balise.find('>').unwrap_or(balise.len());
            let corps = &balise[..fin];
            let nom_b = corps.split_whitespace().next().unwrap_or("");
            let local = nom_b.rsplit(':').next().unwrap_or(nom_b);
            match local {
                "basematerials" | "colorgroup" => {
                    groupe = attribut(corps, "id").and_then(|v| v.parse().ok());
                    idx_groupe = 0;
                }
                "/basematerials" | "/colorgroup" => groupe = None,
                "base" | "color" => {
                    if let Some(g) = groupe {
                        let c = attribut(corps, "displaycolor")
                            .or_else(|| attribut(corps, "color"))
                            .and_then(|s| depuis_hex(&s))
                            .unwrap_or(COULEUR_BASE);
                        let i = enregistrer(c, &mut palette);
                        materiaux.insert((g, idx_groupe), i);
                        idx_groupe += 1;
                    }
                }
                "object" => {
                    obj_pid = attribut(corps, "pid").and_then(|v| v.parse().ok());
                    obj_pindex = attribut(corps, "pindex").and_then(|v| v.parse().ok()).unwrap_or(0);
                    part = Maillage::default();
                    part_c.clear();
                }
                "vertex" => {
                    let f = |k: &str| attribut(corps, k).and_then(|v| v.parse().ok()).unwrap_or(0.0);
                    part.sommets.push([f("x"), f("y"), f("z")]);
                }
                "triangle" => {
                    let u = |k: &str| attribut(corps, k).and_then(|v| v.parse::<u32>().ok());
                    part.faces
                        .push([u("v1").unwrap_or(0), u("v2").unwrap_or(0), u("v3").unwrap_or(0)]);
                    let pid = u("pid").or(obj_pid);
                    let p1 = u("p1").unwrap_or(obj_pindex);
                    part_c.push(pid.and_then(|g| materiaux.get(&(g, p1)).copied()).unwrap_or(0));
                }
                "/object" => {
                    let n = part.sommets.len() as u32;
                    if part.faces.iter().any(|f| f.iter().any(|&i| i >= n)) {
                        bail!("3MF invalide : indice de sommet hors limites.");
                    }
                    tm.ajouter(&part);
                    faces_c.append(&mut part_c);
                    part = Maillage::default();
                }
                _ => {}
            }
        }
    }
    if tm.faces.is_empty() || palette.len() < 2 || faces_c.len() != tm.faces.len() {
        return Ok(None);
    }
    Ok(Some((
        tm,
        Peinture {
            palette,
            faces: faces_c,
        },
    )))
}

/// Indices de palette réellement utilisés, dans l'ordre, et table de renumérotation.
fn utilises(p: &Peinture) -> (Vec<usize>, Vec<u8>) {
    let mut vu = vec![false; p.palette.len()];
    for &f in &p.faces {
        vu[f as usize] = true;
    }
    let anciens: Vec<usize> = (0..p.palette.len()).filter(|&i| vu[i]).collect();
    let mut remap = vec![0u8; p.palette.len()];
    for (n, &a) in anciens.iter().enumerate() {
        remap[a] = n as u8;
    }
    (anciens, remap)
}

fn valider(tm: &Maillage, p: &Peinture) -> Result<()> {
    if p.faces.len() != tm.faces.len() {
        bail!("Le nombre de couleurs ne correspond pas au nombre de triangles.");
    }
    if p.palette.is_empty() || p.faces.iter().any(|&f| f as usize >= p.palette.len()) {
        bail!("Indice de couleur hors de la palette.");
    }
    Ok(())
}

fn xml_echap(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 3MF d'un seul objet, avec une couleur (matériau de base) par triangle.
pub fn ecrire_3mf(tm: &Maillage, p: &Peinture, nom: &str, chemin: &Path) -> Result<()> {
    use std::fmt::Write as _;
    valider(tm, p)?;
    let (anciens, remap) = utilises(p);
    let mut m = String::with_capacity(1 << 20);
    m.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<model unit=\"millimeter\" xml:lang=\"fr-CA\" \
         xmlns=\"http://schemas.microsoft.com/3dmanufacturing/core/2015/02\">\n\
         <metadata name=\"Application\">gs3Dcreator</metadata>\n<resources>\n<basematerials id=\"1\">\n",
    );
    for (n, &a) in anciens.iter().enumerate() {
        let _ = writeln!(
            m,
            "<base name=\"Couleur {}\" displaycolor=\"{}\"/>",
            n + 1,
            hex(p.palette[a])
        );
    }
    let _ = writeln!(
        m,
        "</basematerials>\n<object id=\"2\" name=\"{}\" type=\"model\" pid=\"1\" pindex=\"{}\"><mesh><vertices>",
        xml_echap(nom),
        remap[p.faces.first().copied().unwrap_or(0) as usize]
    );
    for v in &tm.sommets {
        let _ = writeln!(m, "<vertex x=\"{:.5}\" y=\"{:.5}\" z=\"{:.5}\"/>", v[0], v[1], v[2]);
    }
    m.push_str("</vertices><triangles>\n");
    for (t, &c) in tm.faces.iter().zip(&p.faces) {
        let _ = writeln!(
            m,
            "<triangle v1=\"{}\" v2=\"{}\" v3=\"{}\" pid=\"1\" p1=\"{}\"/>",
            t[0], t[1], t[2], remap[c as usize]
        );
    }
    m.push_str("</triangles></mesh></object>\n</resources>\n<build>\n<item objectid=\"2\"/>\n</build>\n</model>\n");

    let mut z = zip::ZipWriter::new(File::create(chemin)?);
    let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    z.start_file("[Content_Types].xml", o)?;
    z.write_all(
        b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"model\" ContentType=\"application/vnd.ms-package.3dmanufacturing-3dmodel+xml\"/></Types>\n",
    )?;
    z.start_file("_rels/.rels", o)?;
    z.write_all(
        b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Target=\"/3D/3dmodel.model\" Id=\"rel0\" Type=\"http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel\"/></Relationships>\n",
    )?;
    z.start_file("3D/3dmodel.model", o)?;
    z.write_all(m.as_bytes())?;
    z.finish()?;
    Ok(())
}

/// Sous-maillage formé des triangles d'une couleur (sommets compactés).
pub fn extraire(tm: &Maillage, p: &Peinture, couleur: usize) -> Maillage {
    let mut nouveau: HashMap<u32, u32> = HashMap::new();
    let mut r = Maillage::default();
    for (t, &c) in tm.faces.iter().zip(&p.faces) {
        if c as usize != couleur {
            continue;
        }
        let mut f = [0u32; 3];
        for k in 0..3 {
            f[k] = *nouveau.entry(t[k]).or_insert_with(|| {
                r.sommets.push(tm.sommets[t[k] as usize]);
                (r.sommets.len() - 1) as u32
            });
        }
        r.faces.push(f);
    }
    r
}

/// 3MF multi-parties/multi-objets (un sous-objet par couleur, avec ses coordonnées d'origine).
/// Idéal pour les trancheurs qui préfèrent les pièces séparées (Anycubic Slicer / Kobra, Snapmaker Luban).
pub fn ecrire_3mf_multiparties(tm: &Maillage, p: &Peinture, nom: &str, chemin: &Path) -> Result<()> {
    valider(tm, p)?;
    let (anciens, _) = utilises(p);
    let mut objets: Vec<(String, Maillage)> = Vec::new();
    for (n, &a) in anciens.iter().enumerate() {
        let sous = extraire(tm, p, a);
        if !sous.faces.is_empty() {
            let nom_partie = format!("{nom}_c{}_{}", n + 1, hex(p.palette[a]).trim_start_matches('#'));
            objets.push((nom_partie, sous));
        }
    }
    ml::ecrire_3mf(&objets, chemin)
}

/// Partie anatomique identifiée pour un triangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartieAnatomique {
    Tete,
    Peau,
    Torse,
    Bras,
    Jambes,
    Base,
}

impl PartieAnatomique {
    #[allow(dead_code)]
    pub fn nom_fr(&self) -> &'static str {
        match self {
            Self::Tete => "Tête / Cheveux",
            Self::Peau => "Peau / Visage / Mains",
            Self::Torse => "Torse / Vêtements",
            Self::Bras => "Bras / Épaules",
            Self::Jambes => "Jambes / Pantalon / Chaussures",
            Self::Base => "Socle / Détails",
        }
    }
}

fn normale_face(tm: &Maillage, f: [u32; 3]) -> [f64; 3] {
    let v0 = tm.sommets[f[0] as usize];
    let v1 = tm.sommets[f[1] as usize];
    let v2 = tm.sommets[f[2] as usize];
    let ax = v1[0] - v0[0];
    let ay = v1[1] - v0[1];
    let az = v1[2] - v0[2];
    let bx = v2[0] - v0[0];
    let by = v2[1] - v0[1];
    let bz = v2[2] - v0[2];
    let nx = ay * bz - az * by;
    let ny = az * bx - ax * bz;
    let nz = ax * by - ay * bx;
    let norme = (nx * nx + ny * ny + nz * nz).sqrt();
    if norme > 1e-9 {
        [nx / norme, ny / norme, nz / norme]
    } else {
        [0.0, 0.0, 1.0]
    }
}

/// Segmente chaque triangle du maillage en une partie anatomique en utilisant
/// les repères de sections géométriques (tête, tronc, bras, jambes, socle).
pub fn segmenter_anatomie(tm: &Maillage) -> Vec<PartieAnatomique> {
    let nf = tm.faces.len();
    if nf == 0 {
        return Vec::new();
    }

    // Centroid de chaque face
    let centres: Vec<[f64; 3]> = tm
        .faces
        .iter()
        .map(|f| {
            let v0 = tm.sommets[f[0] as usize];
            let v1 = tm.sommets[f[1] as usize];
            let v2 = tm.sommets[f[2] as usize];
            [
                (v0[0] + v1[0] + v2[0]) / 3.0,
                (v0[1] + v1[1] + v2[1]) / 3.0,
                (v0[2] + v1[2] + v2[2]) / 3.0,
            ]
        })
        .collect();

    let (lo, hi) = tm.bornes();
    let h = (hi[2] - lo[2]).max(1.0);

    // Analyse par repères géométriques avec Manifold si possible
    let rep_opt = ml::vers_manifold(tm).ok().and_then(|m| mo::reperes(&m, h).ok());

    let (z_cou, z_taille, z_hanche, mid_lat, demi_lat, axe_lat_idx) = if let Some(ref r) = rep_opt {
        let ax = if r.axe_lat == "y" { 1 } else { 0 };
        (r.z_cou, r.z_taille, r.z_hanche, r.mid_lat, r.demi_largeur, ax)
    } else {
        // Valeurs heuristiques par défaut en fonction de la boîte englobante
        (
            lo[2] + 0.78 * h,
            lo[2] + 0.52 * h,
            lo[2] + 0.44 * h,
            (lo[0] + hi[0]) / 2.0,
            (hi[0] - lo[0]) / 2.0,
            0,
        )
    };

    let mut parties = Vec::with_capacity(nf);
    for (i, c) in centres.iter().enumerate() {
        let z = c[2];
        let lat = c[axe_lat_idx];
        let dist_lat = (lat - mid_lat).abs();

        // 1. Détection de socle tout en bas (< 2% de la hauteur si le modèle a un fond plat)
        if z < lo[2] + 0.025 * h {
            // Regarder si c'est très large ou plat
            let n = normale_face(tm, tm.faces[i]);
            if n[2].abs() > 0.85 {
                parties.push(PartieAnatomique::Base);
                continue;
            }
        }

        // 2. Tête (au-dessus du cou)
        if z >= z_cou {
            // Différencier le visage/peau du haut de la tête/cheveux par l'avant et la hauteur
            // Les faces orientées vers l'avant (axe orthogonal) peuvent être de la peau
            let axe_prof_idx = 1 - axe_lat_idx;
            let n = normale_face(tm, tm.faces[i]);
            // Face vers l'avant avec z dans les 60% inférieurs de la tête => souvent visage/peau
            if z < z_cou + 0.65 * (hi[2] - z_cou) && n[axe_prof_idx].abs() > 0.35 {
                parties.push(PartieAnatomique::Peau);
            } else {
                parties.push(PartieAnatomique::Tete);
            }
            continue;
        }

        // 3. Jambes (en dessous des hanches)
        if z < z_hanche {
            parties.push(PartieAnatomique::Jambes);
            continue;
        }

        // 4. Tronc vs Bras (entre hanches et cou)
        if z >= z_hanche && z < z_cou {
            // Si la face est excentrée latéralement par rapport au tronc => bras / mains
            let seuil_bras = demi_lat * 0.65;
            if dist_lat > seuil_bras {
                // Les extrémités basses des bras sont souvent des mains (peau)
                if z < z_hanche + 0.25 * (z_cou - z_hanche) {
                    parties.push(PartieAnatomique::Peau);
                } else {
                    parties.push(PartieAnatomique::Bras);
                }
            } else if z > z_taille {
                // Torse / poitrine
                parties.push(PartieAnatomique::Torse);
            } else {
                // Bassin / ceinture / haut des jambes
                parties.push(PartieAnatomique::Jambes);
            }
            continue;
        }

        parties.push(PartieAnatomique::Torse);
    }

    parties
}

/// Proposition de visuel coloré pour l'utilisateur.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PropositionCouleur {
    pub id: String,
    pub titre: String,
    pub description: String,
    /// Palette ordonnée [hex...]
    pub palette: Vec<String>,
    /// Affectation de chaque triangle (indices dans la palette) en Base64
    pub faces_b64: String,
}

/// Génère 2 à 3 propositions de visuels harmonieux et réalistes
/// basés sur les couleurs choisies par l'utilisateur et les pièces anatomiques.
pub fn generer_propositions(
    tm: &Maillage,
    couleurs_utilisateur: &[String],
) -> Result<Vec<PropositionCouleur>> {
    let parties = segmenter_anatomie(tm);
    let nf = tm.faces.len();

    // Nettoyer et normaliser les couleurs fournies
    let mut couleurs_propres: Vec<String> = couleurs_utilisateur
        .iter()
        .filter_map(|c| depuis_hex(c).map(|h| hex(h)))
        .collect();

    // Si aucune couleur n'est fournie, proposer une sélection par défaut
    if couleurs_propres.is_empty() {
        couleurs_propres = vec![
            "#D4A373".into(), // Peau / Teint chaud
            "#264653".into(), // Bleu marine / Vêtements
            "#E76F51".into(), // Terracotta / Vêtement vif
            "#2A9D8F".into(), // Sarcelle / Armure / Pantalon
        ];
    }

    let nb = couleurs_propres.len();
    let mut propositions = Vec::new();

    // Classification approximative des couleurs fournies par leur teinte
    // pour tenter de placer les tons chair/peau sur le visage et les mains
    let mut indices_par_luminance: Vec<usize> = (0..nb).collect();
    indices_par_luminance.sort_by_key(|&idx| {
        let rgb = depuis_hex(&couleurs_propres[idx]).unwrap_or([128, 128, 128]);
        // Luminance perçue
        (rgb[0] as u32 * 299 + rgb[1] as u32 * 587 + rgb[2] as u32 * 114) / 1000
    });

    // Variante 1 : Réaliste / Naturel
    // Peau = couleur claire/chair ou la plus chaude, Torse = couleur contrastée, Jambes = sombre
    {
        let c_peau = indices_par_luminance.last().copied().unwrap_or(0);
        let c_jambes = indices_par_luminance.first().copied().unwrap_or(0);
        let c_torse = (0..nb).find(|&i| i != c_peau && i != c_jambes).unwrap_or(0);
        let c_tete = (0..nb).find(|&i| i != c_peau && i != c_torse).unwrap_or(c_torse);
        let c_bras = c_torse;
        let c_base = c_jambes;

        let mut faces = vec![0u8; nf];
        for (i, p) in parties.iter().enumerate() {
            let col = match p {
                PartieAnatomique::Peau => c_peau,
                PartieAnatomique::Tete => c_tete,
                PartieAnatomique::Torse => c_torse,
                PartieAnatomique::Bras => c_bras,
                PartieAnatomique::Jambes => c_jambes,
                PartieAnatomique::Base => c_base,
            };
            faces[i] = col as u8;
        }

        propositions.push(PropositionCouleur {
            id: "realiste".into(),
            titre: "Réaliste (Contrasté)".into(),
            description: "Distingue la peau, le vêtement principal et les jambes avec une hiérarchie naturelle.".into(),
            palette: couleurs_propres.clone(),
            faces_b64: B64.encode(&faces),
        });
    }

    // Variante 2 : Tenue stylisée / Aventure
    // Le torse et les bras ont une couleur forte, la tête/cheveux a une couleur différente
    {
        let c_torse = indices_par_luminance.first().copied().unwrap_or(0);
        let c_peau = indices_par_luminance.last().copied().unwrap_or(0);
        let c_jambes = (0..nb).find(|&i| i != c_torse && i != c_peau).unwrap_or(c_torse);
        let c_bras = (0..nb).find(|&i| i != c_torse && i != c_peau && i != c_jambes).unwrap_or(c_torse);
        let c_tete = (0..nb).find(|&i| i != c_peau && i != c_torse).unwrap_or(c_torse);
        let c_base = c_jambes;

        let mut faces = vec![0u8; nf];
        for (i, p) in parties.iter().enumerate() {
            let col = match p {
                PartieAnatomique::Peau => c_peau,
                PartieAnatomique::Tete => c_tete,
                PartieAnatomique::Torse => c_torse,
                PartieAnatomique::Bras => c_bras,
                PartieAnatomique::Jambes => c_jambes,
                PartieAnatomique::Base => c_base,
            };
            faces[i] = col as u8;
        }

        propositions.push(PropositionCouleur {
            id: "aventure".into(),
            titre: "Harmonie Équilibrée".into(),
            description: "Torse et bras différenciés pour mettre en valeur les volumes et la pose de la figurine.".into(),
            palette: couleurs_propres.clone(),
            faces_b64: B64.encode(&faces),
        });
    }

    // Variante 3 : Tonalités inversées / Dynamique
    if nb >= 3 {
        let mut cycle: Vec<usize> = (0..nb).collect();
        cycle.rotate_right(1);
        let mut faces = vec![0u8; nf];
        for (i, p) in parties.iter().enumerate() {
            let col = match p {
                PartieAnatomique::Peau => cycle[nb - 1],
                PartieAnatomique::Tete => cycle[0],
                PartieAnatomique::Torse => cycle[1 % nb],
                PartieAnatomique::Bras => cycle[2 % nb],
                PartieAnatomique::Jambes => cycle[0],
                PartieAnatomique::Base => cycle[1 % nb],
            };
            faces[i] = col as u8;
        }

        propositions.push(PropositionCouleur {
            id: "dynamique".into(),
            titre: "Variante Dynamique".into(),
            description: "Répartition alternative des couleurs pour un rendu moderne ou fantastique.".into(),
            palette: couleurs_propres.clone(),
            faces_b64: B64.encode(&faces),
        });
    }

    Ok(propositions)
}

/// Un STL par couleur (mêmes coordonnées : ils se superposent dans le trancheur), réunis dans un ZIP.
/// Renvoie le chemin du ZIP et, par couleur utilisée, (couleur, nombre de triangles, nom du STL).
pub fn ecrire_zip_stl(
    tm: &Maillage,
    p: &Peinture,
    nom: &str,
    dossier: &Path,
) -> Result<(PathBuf, Vec<([u8; 3], usize, String)>)> {
    valider(tm, p)?;
    let (anciens, _) = utilises(p);
    let zip_chemin = dossier.join(format!("{nom}_couleurs_stl.zip"));
    let mut z = zip::ZipWriter::new(File::create(&zip_chemin)?);
    let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut infos = Vec::new();
    for (n, &a) in anciens.iter().enumerate() {
        let sous = extraire(tm, p, a);
        let fichier = format!("{nom}_{:02}_{}.stl", n + 1, hex(p.palette[a]).trim_start_matches('#'));
        let chemin = dossier.join(&fichier);
        ml::ecrire_stl(&sous, &chemin)?;
        z.start_file(&fichier, o)?;
        z.write_all(&std::fs::read(&chemin)?)?;
        infos.push((p.palette[a], sous.faces.len(), fichier));
    }
    z.finish()?;
    Ok((zip_chemin, infos))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube() -> Maillage {
        let sommets = vec![
            [0., 0., 0.],
            [10., 0., 0.],
            [10., 10., 0.],
            [0., 10., 0.],
            [0., 0., 10.],
            [10., 0., 10.],
            [10., 10., 10.],
            [0., 10., 10.],
        ];
        let faces = vec![
            [0, 2, 1],
            [0, 3, 2],
            [4, 5, 6],
            [4, 6, 7],
            [0, 1, 5],
            [0, 5, 4],
            [1, 2, 6],
            [1, 6, 5],
            [2, 3, 7],
            [2, 7, 6],
            [3, 0, 4],
            [3, 4, 7],
        ];
        Maillage { sommets, faces }
    }

    #[test]
    fn hex_aller_retour() {
        assert_eq!(depuis_hex("#FF8000"), Some([255, 128, 0]));
        assert_eq!(depuis_hex("ff800080"), Some([255, 128, 0]));
        assert_eq!(depuis_hex("#12"), None);
        assert_eq!(depuis_hex("#ééé"), None);
        assert_eq!(hex([1, 2, 255]), "#0102FF");
    }

    #[test]
    fn export_puis_relecture() {
        let tm = cube();
        let p = Peinture {
            palette: vec![COULEUR_BASE, [255, 0, 0], [0, 0, 255], [0, 255, 0]],
            // la couleur 2 (bleu) n'est pas utilisée : elle doit disparaître, le vert devenir l'indice 2
            faces: vec![0, 0, 1, 1, 3, 3, 0, 0, 1, 1, 3, 3],
        };
        let d = std::env::temp_dir().join(format!("gs3d-couleur-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("cube.3mf");
        ecrire_3mf(&tm, &p, "cube", &f).unwrap();
        let (tm2, p2) = charger(&f).unwrap();
        assert_eq!(tm2.faces.len(), 12);
        assert_eq!(p2.palette[1..], [[255, 0, 0], [0, 255, 0]]);
        // couleurs d'origine retrouvées triangle par triangle
        for (a, b) in p.faces.iter().zip(&p2.faces) {
            assert_eq!(p.palette[*a as usize], p2.palette[*b as usize]);
        }
        let (zp, infos) = ecrire_zip_stl(&tm, &p, "cube", &d).unwrap();
        assert!(zp.is_file());
        assert_eq!(infos.len(), 3);
        assert_eq!(infos.iter().map(|i| i.1).sum::<usize>(), 12);
        for (_, _, nom) in &infos {
            assert!(!ml::charger_fichier(&d.join(nom)).unwrap().faces.is_empty());
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn indice_invalide_refuse() {
        let tm = cube();
        let p = Peinture {
            palette: vec![COULEUR_BASE],
            faces: vec![1; 12],
        };
        assert!(ecrire_3mf(&tm, &p, "x", Path::new("/tmp/x.3mf")).is_err());
    }

    #[test]
    fn test_propositions_et_multiparties() {
        let tm = cube();
        let props = generer_propositions(&tm, &["#FF0000".into(), "#00FF00".into(), "#0000FF".into()]).unwrap();
        assert!(!props.is_empty());
        assert!(props.len() >= 2);
        for p in &props {
            assert!(!p.faces_b64.is_empty());
            assert_eq!(p.palette.len(), 3);
        }

        let p = Peinture {
            palette: vec![COULEUR_BASE, [255, 0, 0], [0, 255, 0]],
            faces: vec![0, 0, 1, 1, 2, 2, 0, 0, 1, 1, 2, 2],
        };
        let d = std::env::temp_dir().join(format!("gs3d-multiparties-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("cube_parts.3mf");
        ecrire_3mf_multiparties(&tm, &p, "cube", &f).unwrap();
        assert!(f.is_file());
        let _ = std::fs::remove_dir_all(d);
    }
}
