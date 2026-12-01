//! Coloriage intelligent et préparation à l'impression multicolore (inspiré de Hi3D Multicolore) :
//! - Lecture des couleurs et textures UV depuis 3MF, GLB/glTF, OBJ (+MTL/textures) et PLY
//! - Quantification perceptuelle (CIELAB K-means++) en N bobines + lissage spatial + nettoyage anti-purge
//! - Correspondance avec une bibliothèque de filaments PLA standards réels
//! - Segmentation géométrique par coques connexes, sillons concaves et morphologie pour les STL monochromes
//! - Coloration hybride par projection d'image de référence et propositions assistées par LLM Vision
//! - Export 3MF standard (par triangle), 3MF multi-parties (Snapmaker / Anycubic / Orca) et ZIP de STL.

use std::collections::{HashMap, VecDeque};
use std::f64::consts::PI;
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

use crate::maillage::{self as ml, M4, Maillage, V3};

/// Couleur des triangles non peints (indice 0 de la palette).
pub const COULEUR_BASE: [u8; 3] = [0xBD, 0xB8, 0xAE];

/// Catalogue de filaments PLA standards réels pour correspondance automatique.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct FilamentPla {
    pub code: &'static str,
    pub nom: &'static str,
    pub hex: &'static str,
    pub rgb: [u8; 3],
}

pub const FILAMENTS_PLA: &[FilamentPla] = &[
    FilamentPla { code: "pla_blanc", nom: "PLA Blanc Jade", hex: "#F5F5F2", rgb: [0xF5, 0xF5, 0xF2] },
    FilamentPla { code: "pla_noir", nom: "PLA Noir Charbon", hex: "#1F2024", rgb: [0x1F, 0x20, 0x24] },
    FilamentPla { code: "pla_gris", nom: "PLA Gris Cendre", hex: "#8E9299", rgb: [0x8E, 0x92, 0x99] },
    FilamentPla { code: "pla_argent", nom: "PLA Argent Métal", hex: "#B8BDC4", rgb: [0xB8, 0xBD, 0xC4] },
    FilamentPla { code: "pla_ivoire", nom: "PLA Ivoire / Os", hex: "#DDD4C2", rgb: [0xDD, 0xD4, 0xC2] },
    FilamentPla { code: "pla_peau_claire", nom: "PLA Beige Peau", hex: "#E6B896", rgb: [0xE6, 0xB8, 0x96] },
    FilamentPla { code: "pla_peau_doree", nom: "PLA Peau Dorée", hex: "#C68B59", rgb: [0xC6, 0x8B, 0x59] },
    FilamentPla { code: "pla_brun", nom: "PLA Brun Chocolat", hex: "#5C3A24", rgb: [0x5C, 0x3A, 0x24] },
    FilamentPla { code: "pla_caramel", nom: "PLA Bois / Caramel", hex: "#9E6B43", rgb: [0x9E, 0x6B, 0x43] },
    FilamentPla { code: "pla_rouge", nom: "PLA Rouge Écarlate", hex: "#D92B2B", rgb: [0xD9, 0x2B, 0x2B] },
    FilamentPla { code: "pla_bordeaux", nom: "PLA Rouge Sombre", hex: "#8C1D24", rgb: [0x8C, 0x1D, 0x24] },
    FilamentPla { code: "pla_orange", nom: "PLA Orange Mandarine", hex: "#F26B1D", rgb: [0xF2, 0x6B, 0x1D] },
    FilamentPla { code: "pla_jaune", nom: "PLA Jaune Tournesol", hex: "#F2C811", rgb: [0xF2, 0xC8, 0x11] },
    FilamentPla { code: "pla_or", nom: "PLA Or Doré", hex: "#D4A024", rgb: [0xD4, 0xA0, 0x24] },
    FilamentPla { code: "pla_vert", nom: "PLA Vert Bambou", hex: "#2E9E5B", rgb: [0x2E, 0x9E, 0x5B] },
    FilamentPla { code: "pla_vert_foret", nom: "PLA Vert Forêt", hex: "#245436", rgb: [0x24, 0x54, 0x36] },
    FilamentPla { code: "pla_olive", nom: "PLA Vert Olive", hex: "#6E7843", rgb: [0x6E, 0x78, 0x43] },
    FilamentPla { code: "pla_cyan", nom: "PLA Cyan Turquoise", hex: "#17A2A8", rgb: [0x17, 0xA2, 0xA8] },
    FilamentPla { code: "pla_bleu_ciel", nom: "PLA Bleu Ciel", hex: "#4DA6E8", rgb: [0x4D, 0xA6, 0xE8] },
    FilamentPla { code: "pla_bleu", nom: "PLA Bleu Cobalt", hex: "#1E56C5", rgb: [0x1E, 0x56, 0xC5] },
    FilamentPla { code: "pla_marine", nom: "PLA Bleu Marine", hex: "#1D2E4A", rgb: [0x1D, 0x2E, 0x4A] },
    FilamentPla { code: "pla_violet", nom: "PLA Violet Royal", hex: "#6E3EB8", rgb: [0x6E, 0x3E, 0xB8] },
    FilamentPla { code: "pla_magenta", nom: "PLA Magenta", hex: "#C72C7E", rgb: [0xC7, 0x2C, 0x7E] },
    FilamentPla { code: "pla_rose", nom: "PLA Rose Sakura", hex: "#E87EA1", rgb: [0xE8, 0x7E, 0xA1] },
];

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

/// Résultat complet du chargement d'un modèle pour l'atelier Colorier.
#[derive(Clone, Debug)]
pub struct ModeleCouleur {
    pub tm: Maillage,
    pub peinture: Peinture,
    /// Couleur RGB brute par triangle si le fichier contenait une texture ou des couleurs.
    pub rgb_source: Option<Vec<[u8; 3]>>,
    /// Nature de la couleur détectée : "aucune", "3mf", "texture", "sommets".
    pub source_couleur: String,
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

// ---------------------------------------------------------------------- colorimétrie CIELAB

fn srgb_vers_lin(c: u8) -> f32 {
    let v = c as f32 / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn lin_vers_srgb_u8(v: f32) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let s = if v <= 0.0031308 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

pub fn rgb_vers_lab(rgb: [u8; 3]) -> [f32; 3] {
    let r = srgb_vers_lin(rgb[0]);
    let g = srgb_vers_lin(rgb[1]);
    let b = srgb_vers_lin(rgb[2]);
    let x = (0.4124564 * r + 0.3575761 * g + 0.1804375 * b) / 0.95047;
    let y = 0.2126729 * r + 0.7151522 * g + 0.0721750 * b;
    let z = (0.0193339 * r + 0.1191920 * g + 0.9503041 * b) / 1.08883;
    let f = |t: f32| {
        if t > 0.008856 {
            t.cbrt()
        } else {
            7.787 * t + 16.0 / 116.0
        }
    };
    let (fx, fy, fz) = (f(x), f(y), f(z));
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

pub fn lab_vers_rgb(lab: [f32; 3]) -> [u8; 3] {
    let fy = (lab[0] + 16.0) / 116.0;
    let fx = lab[1] / 500.0 + fy;
    let fz = fy - lab[2] / 200.0;
    let inv = |t: f32| {
        let t3 = t * t * t;
        if t3 > 0.008856 {
            t3
        } else {
            (t - 16.0 / 116.0) / 7.787
        }
    };
    let x = inv(fx) * 0.95047;
    let y = inv(fy);
    let z = inv(fz) * 1.08883;
    let r = 3.2404542 * x - 1.5371385 * y - 0.4985314 * z;
    let g = -0.9692660 * x + 1.8760108 * y + 0.0415560 * z;
    let b = 0.0556434 * x - 0.2040259 * y + 1.0572252 * z;
    [lin_vers_srgb_u8(r), lin_vers_srgb_u8(g), lin_vers_srgb_u8(b)]
}

#[inline]
fn dist_lab2(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dl = a[0] - b[0];
    let da = a[1] - b[1];
    let db = a[2] - b[2];
    dl * dl + da * da + db * db
}

/// Renvoie le filament PLA standard le plus proche d'une couleur RGB donnée.
pub fn filament_proche(rgb: [u8; 3]) -> &'static FilamentPla {
    let lab = rgb_vers_lab(rgb);
    FILAMENTS_PLA
        .iter()
        .min_by(|a, b| {
            dist_lab2(lab, rgb_vers_lab(a.rgb))
                .partial_cmp(&dist_lab2(lab, rgb_vers_lab(b.rgb)))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(&FILAMENTS_PLA[0])
}

/// Accroche une liste de couleurs aux filaments PLA distincts les plus proches.
pub fn accrocher_filaments_distincts(couleurs: &[[u8; 3]]) -> Vec<[u8; 3]> {
    let mut pris = vec![false; FILAMENTS_PLA.len()];
    let mut out = Vec::with_capacity(couleurs.len());
    for &c in couleurs {
        let lab = rgb_vers_lab(c);
        let mut meilleur = None;
        for (i, f) in FILAMENTS_PLA.iter().enumerate() {
            if pris[i] {
                continue;
            }
            let d = dist_lab2(lab, rgb_vers_lab(f.rgb));
            if meilleur.is_none_or(|(_, md)| d < md) {
                meilleur = Some((i, d));
            }
        }
        if let Some((idx, _)) = meilleur {
            pris[idx] = true;
            out.push(FILAMENTS_PLA[idx].rgb);
        } else {
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------------- topologie et soudure

/// Soude les sommets confondus sans supprimer ni réordonner les faces (préserve `faces.len()`).
pub fn souder_sommets_sans_perte(tm: &mut Maillage) {
    if tm.sommets.is_empty() {
        return;
    }
    let e = tm.etendue();
    let diag = (e[0] * e[0] + e[1] * e[1] + e[2] * e[2]).sqrt().max(1e-3);
    let tol = (diag * 1e-6).max(1e-7);
    let mut index: HashMap<[i64; 3], u32> = HashMap::with_capacity(tm.sommets.len());
    let mut nouveaux = Vec::with_capacity(tm.sommets.len());
    let mut remap = Vec::with_capacity(tm.sommets.len());
    for v in &tm.sommets {
        let k = [
            (v[0] / tol).round() as i64,
            (v[1] / tol).round() as i64,
            (v[2] / tol).round() as i64,
        ];
        let id = *index.entry(k).or_insert_with(|| {
            nouveaux.push(*v);
            (nouveaux.len() - 1) as u32
        });
        remap.push(id);
    }
    tm.sommets = nouveaux;
    for f in &mut tm.faces {
        f[0] = remap[f[0] as usize];
        f[1] = remap[f[1] as usize];
        f[2] = remap[f[2] as usize];
    }
}

/// Normalise l'échelle des modèles IA unitaires (mètres -> ~150 mm) et pose sur Z=0 si pertinent.
fn normaliser_echelle_ia(tm: &mut Maillage, orienter_y_up: bool) {
    if orienter_y_up {
        tm.transformer(&ml::rotation(PI / 2.0, V3::x()));
    }
    let e = tm.etendue();
    let max_dim = e[0].max(e[1]).max(e[2]);
    if max_dim > 1e-6 && max_dim <= 2.5 {
        let h = e[2].max(1e-4);
        tm.mettre_a_echelle(150.0 / h);
    }
    if orienter_y_up || max_dim <= 2.5 {
        let (lo, hi) = tm.bornes();
        tm.translater([-(lo[0] + hi[0]) / 2.0, -(lo[1] + hi[1]) / 2.0, -lo[2]]);
    }
}

/// Graphe d'adjacence rapide (3 voisins par triangle, -1 si bord libre).
pub fn construire_voisins(tm: &Maillage) -> Vec<[i32; 3]> {
    let nf = tm.faces.len();
    let mut voisins = vec![[-1i32; 3]; nf];
    let mut aretes: HashMap<(u32, u32), (usize, usize)> = HashMap::with_capacity(nf * 3 / 2);
    for (f, tri) in tm.faces.iter().enumerate() {
        for k in 0..3 {
            let a = tri[k];
            let b = tri[(k + 1) % 3];
            if a == b {
                continue;
            }
            let cle = if a < b { (a, b) } else { (b, a) };
            if let Some((of, ok)) = aretes.remove(&cle) {
                voisins[f][k] = of as i32;
                voisins[of][ok] = f as i32;
            } else {
                aretes.insert(cle, (f, k));
            }
        }
    }
    voisins
}

struct GeometrieFaces {
    centres: Vec<[f32; 3]>,
    normales: Vec<[f32; 3]>,
    aires: Vec<f32>,
    aire_totale: f64,
}

fn calculer_geometrie_faces(tm: &Maillage) -> GeometrieFaces {
    let nf = tm.faces.len();
    let mut centres = Vec::with_capacity(nf);
    let mut normales = Vec::with_capacity(nf);
    let mut aires = Vec::with_capacity(nf);
    let mut aire_totale = 0.0f64;

    for f in &tm.faces {
        let v0 = tm.sommets[f[0] as usize];
        let v1 = tm.sommets[f[1] as usize];
        let v2 = tm.sommets[f[2] as usize];
        centres.push([
            ((v0[0] + v1[0] + v2[0]) / 3.0) as f32,
            ((v0[1] + v1[1] + v2[1]) / 3.0) as f32,
            ((v0[2] + v1[2] + v2[2]) / 3.0) as f32,
        ]);
        let ax = v1[0] - v0[0];
        let ay = v1[1] - v0[1];
        let az = v1[2] - v0[2];
        let bx = v2[0] - v0[0];
        let by = v2[1] - v0[1];
        let bz = v2[2] - v0[2];
        let nx = ay * bz - az * by;
        let ny = az * bx - ax * bz;
        let nz = ax * by - ay * bx;
        let l = (nx * nx + ny * ny + nz * nz).sqrt();
        let aire = (0.5 * l) as f32;
        aires.push(aire);
        aire_totale += aire as f64;
        if l > 1e-12 {
            normales.push([(nx / l) as f32, (ny / l) as f32, (nz / l) as f32]);
        } else {
            normales.push([0.0, 0.0, 1.0]);
        }
    }

    GeometrieFaces {
        centres,
        normales,
        aires,
        aire_totale: aire_totale.max(1e-9),
    }
}

// ---------------------------------------------------------------------- chargement couleurs/textures

/// Charge un modèle (compatibilité directe : renvoie `(Maillage, Peinture)`).
#[allow(dead_code)]
pub fn charger(chemin: &Path) -> Result<(Maillage, Peinture)> {
    let mc = charger_complet(chemin, 6)?;
    Ok((mc.tm, mc.peinture))
}

/// Charge un modèle avec extraction des textures UV / couleurs de sommets (GLB, OBJ, PLY, 3MF)
/// et quantification initiale si le modèle est texturé.
pub fn charger_complet(chemin: &Path, nb_bobines_defaut: usize) -> Result<ModeleCouleur> {
    let ext = ml::extension(chemin);
    if ext == "3mf"
        && let Some((mut tm, peinture)) = lire_3mf_couleurs(chemin)?
    {
        souder_sommets_sans_perte(&mut tm);
        let rgb: Vec<[u8; 3]> = peinture
            .faces
            .iter()
            .map(|&i| peinture.palette.get(i as usize).copied().unwrap_or(COULEUR_BASE))
            .collect();
        return Ok(ModeleCouleur {
            tm,
            peinture,
            rgb_source: Some(rgb),
            source_couleur: "3mf".into(),
        });
    }

    if (ext == "glb" || ext == "gltf")
        && let Ok(Some((tm, rgb, genre))) = lire_gltf_couleurs(chemin)
    {
        let peinture = quantifier_en_peinture(&tm, &rgb, nb_bobines_defaut.clamp(2, 12), false, 0.0012);
        return Ok(ModeleCouleur {
            tm,
            peinture,
            rgb_source: Some(rgb),
            source_couleur: genre,
        });
    }

    if ext == "obj"
        && let Ok(Some((tm, rgb, genre))) = lire_obj_couleurs(chemin)
    {
        let peinture = quantifier_en_peinture(&tm, &rgb, nb_bobines_defaut.clamp(2, 12), false, 0.0012);
        return Ok(ModeleCouleur {
            tm,
            peinture,
            rgb_source: Some(rgb),
            source_couleur: genre,
        });
    }

    if ext == "ply"
        && let Ok(Some((tm, rgb))) = lire_ply_couleurs(chemin)
    {
        let peinture = quantifier_en_peinture(&tm, &rgb, nb_bobines_defaut.clamp(2, 12), false, 0.0012);
        return Ok(ModeleCouleur {
            tm,
            peinture,
            rgb_source: Some(rgb),
            source_couleur: "sommets".into(),
        });
    }

    let mut tm = ml::charger_fichier(chemin)?;
    if ext == "glb" || ext == "gltf" {
        normaliser_echelle_ia(&mut tm, true);
    } else if ext == "obj" {
        normaliser_echelle_ia(&mut tm, false);
    }
    souder_sommets_sans_perte(&mut tm);
    let n = tm.faces.len();
    Ok(ModeleCouleur {
        tm,
        peinture: Peinture::vierge(n),
        rgb_source: None,
        source_couleur: "aucune".into(),
    })
}

fn echantillonner_gltf_img(img: &gltf::image::Data, u: f32, v: f32) -> [u8; 3] {
    if img.width == 0 || img.height == 0 || img.pixels.is_empty() {
        return [200, 200, 200];
    }
    let u = u.rem_euclid(1.0);
    let v = v.rem_euclid(1.0);
    let x = ((u * img.width as f32) as u32).min(img.width - 1);
    let y = ((v * img.height as f32) as u32).min(img.height - 1);
    let idx = (y * img.width + x) as usize;
    use gltf::image::Format;
    match img.format {
        Format::R8G8B8 => {
            let o = idx * 3;
            if o + 2 < img.pixels.len() {
                [img.pixels[o], img.pixels[o + 1], img.pixels[o + 2]]
            } else {
                [200, 200, 200]
            }
        }
        Format::R8G8B8A8 => {
            let o = idx * 4;
            if o + 2 < img.pixels.len() {
                [img.pixels[o], img.pixels[o + 1], img.pixels[o + 2]]
            } else {
                [200, 200, 200]
            }
        }
        Format::R8 => {
            let g = img.pixels.get(idx).copied().unwrap_or(200);
            [g, g, g]
        }
        Format::R8G8 => {
            let o = idx * 2;
            let g = img.pixels.get(o).copied().unwrap_or(200);
            [g, g, g]
        }
        Format::R16G16B16 => {
            let o = idx * 6;
            if o + 5 < img.pixels.len() {
                [img.pixels[o + 1], img.pixels[o + 3], img.pixels[o + 5]]
            } else {
                [200, 200, 200]
            }
        }
        Format::R16G16B16A16 => {
            let o = idx * 8;
            if o + 5 < img.pixels.len() {
                [img.pixels[o + 1], img.pixels[o + 3], img.pixels[o + 5]]
            } else {
                [200, 200, 200]
            }
        }
        _ => [200, 200, 200],
    }
}

fn lire_gltf_couleurs(chemin: &Path) -> Result<Option<(Maillage, Vec<[u8; 3]>, String)>> {
    let (doc, buffers, images) = gltf::import(chemin).context("Lecture du glTF/GLB impossible")?;
    let mut tm = Maillage::default();
    let mut rgb_faces: Vec<[u8; 3]> = Vec::new();
    let mut a_texture = false;
    let mut a_sommets_col = false;
    let mut a_mat_col = false;

    #[allow(clippy::too_many_arguments)]
    fn parcourir(
        n: gltf::Node,
        parent: M4,
        buffers: &[gltf::buffer::Data],
        images: &[gltf::image::Data],
        tm: &mut Maillage,
        rgb_faces: &mut Vec<[u8; 3]>,
        a_texture: &mut bool,
        a_sommets_col: &mut bool,
        a_mat_col: &mut bool,
    ) {
        let local = M4::from_column_slice(
            &n.transform()
                .matrix()
                .concat()
                .iter()
                .map(|&v| v as f64)
                .collect::<Vec<_>>(),
        );
        let monde = parent * local;
        if let Some(mesh) = n.mesh() {
            for prim in mesh.primitives() {
                if prim.mode() != gltf::mesh::Mode::Triangles {
                    continue;
                }
                let r = prim.reader(|b| Some(&buffers[b.index()]));
                let Some(pos) = r.read_positions() else { continue };
                let sommets: Vec<[f64; 3]> = pos.map(|p| [p[0] as f64, p[1] as f64, p[2] as f64]).collect();
                let idx: Vec<u32> = match r.read_indices() {
                    Some(i) => i.into_u32().collect(),
                    None => (0..sommets.len() as u32).collect(),
                };
                let pbr = prim.material().pbr_metallic_roughness();
                let facteur = pbr.base_color_factor();
                if (facteur[0] - 1.0).abs() > 0.02
                    || (facteur[1] - 1.0).abs() > 0.02
                    || (facteur[2] - 1.0).abs() > 0.02
                {
                    *a_mat_col = true;
                }
                let col_sommets: Option<Vec<[f32; 4]>> = r.read_colors(0).map(|c| c.into_rgba_f32().collect());
                if col_sommets.is_some() {
                    *a_sommets_col = true;
                }
                let tex_info = pbr.base_color_texture();
                let uvs: Option<(usize, Vec<[f32; 2]>)> = tex_info.and_then(|ti| {
                    let img_idx = ti.texture().source().index();
                    if img_idx < images.len() {
                        r.read_tex_coords(ti.tex_coord())
                            .map(|tc| (img_idx, tc.into_f32().collect()))
                    } else {
                        None
                    }
                });
                if uvs.is_some() {
                    *a_texture = true;
                }

                let mut faces = Vec::with_capacity(idx.len() / 3);
                for c in idx.chunks(3) {
                    if c.len() < 3 {
                        continue;
                    }
                    let (i0, i1, i2) = (c[0] as usize, c[1] as usize, c[2] as usize);
                    if i0 >= sommets.len() || i1 >= sommets.len() || i2 >= sommets.len() {
                        continue;
                    }
                    faces.push([c[0], c[1], c[2]]);

                    // Calcul de la couleur moyenne du triangle
                    let mut rgb = [
                        lin_vers_srgb_u8(facteur[0]),
                        lin_vers_srgb_u8(facteur[1]),
                        lin_vers_srgb_u8(facteur[2]),
                    ];

                    if let Some((img_idx, ref tc)) = uvs
                        && i0 < tc.len()
                        && i1 < tc.len()
                        && i2 < tc.len()
                    {
                        let img = &images[img_idx];
                        let uv0 = tc[i0];
                        let uv1 = tc[i1];
                        let uv2 = tc[i2];
                        let uc = (uv0[0] + uv1[0] + uv2[0]) / 3.0;
                        let vc = (uv0[1] + uv1[1] + uv2[1]) / 3.0;
                        // 4 points légèrement contractés vers le centre pour éviter le saignement des bords d'atlas UV
                        let pts = [
                            (uc, vc),
                            (0.7 * uv0[0] + 0.3 * uc, 0.7 * uv0[1] + 0.3 * vc),
                            (0.7 * uv1[0] + 0.3 * uc, 0.7 * uv1[1] + 0.3 * vc),
                            (0.7 * uv2[0] + 0.3 * uc, 0.7 * uv2[1] + 0.3 * vc),
                        ];
                        let (mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32);
                        for (k, (u, v)) in pts.iter().enumerate() {
                            let w = if k == 0 { 2 } else { 1 };
                            let px = echantillonner_gltf_img(img, *u, *v);
                            sr += px[0] as u32 * w;
                            sg += px[1] as u32 * w;
                            sb += px[2] as u32 * w;
                        }
                        let mr = (sr / 5) as f32 / 255.0;
                        let mg = (sg / 5) as f32 / 255.0;
                        let mb = (sb / 5) as f32 / 255.0;
                        let fr = lin_vers_srgb_u8(facteur[0]) as f32 / 255.0;
                        let fg = lin_vers_srgb_u8(facteur[1]) as f32 / 255.0;
                        let fb = lin_vers_srgb_u8(facteur[2]) as f32 / 255.0;
                        rgb = [
                            (mr * fr * 255.0).round().clamp(0.0, 255.0) as u8,
                            (mg * fg * 255.0).round().clamp(0.0, 255.0) as u8,
                            (mb * fb * 255.0).round().clamp(0.0, 255.0) as u8,
                        ];
                    } else if let Some(ref vc) = col_sommets
                        && i0 < vc.len()
                        && i1 < vc.len()
                        && i2 < vc.len()
                    {
                        let r_lin = (vc[i0][0] + vc[i1][0] + vc[i2][0]) / 3.0 * facteur[0];
                        let g_lin = (vc[i0][1] + vc[i1][1] + vc[i2][1]) / 3.0 * facteur[1];
                        let b_lin = (vc[i0][2] + vc[i1][2] + vc[i2][2]) / 3.0 * facteur[2];
                        rgb = [
                            lin_vers_srgb_u8(r_lin),
                            lin_vers_srgb_u8(g_lin),
                            lin_vers_srgb_u8(b_lin),
                        ];
                    }
                    rgb_faces.push(rgb);
                }
                let mut part = Maillage { sommets, faces };
                part.transformer(&monde);
                tm.ajouter(&part);
            }
        }
        for c in n.children() {
            parcourir(
                c,
                monde,
                buffers,
                images,
                tm,
                rgb_faces,
                a_texture,
                a_sommets_col,
                a_mat_col,
            );
        }
    }

    let scene = doc.default_scene().or_else(|| doc.scenes().next());
    match scene {
        Some(s) => {
            for n in s.nodes() {
                parcourir(
                    n,
                    M4::identity(),
                    &buffers,
                    &images,
                    &mut tm,
                    &mut rgb_faces,
                    &mut a_texture,
                    &mut a_sommets_col,
                    &mut a_mat_col,
                );
            }
        }
        None => {
            for n in doc.nodes() {
                parcourir(
                    n,
                    M4::identity(),
                    &buffers,
                    &images,
                    &mut tm,
                    &mut rgb_faces,
                    &mut a_texture,
                    &mut a_sommets_col,
                    &mut a_mat_col,
                );
            }
        }
    }

    if tm.faces.is_empty() || (!a_texture && !a_sommets_col && !a_mat_col) {
        return Ok(None);
    }
    // Vérifier qu'il y a au moins un minimum de variété colorimétrique (pas un modèle 100% gris uniforme)
    let premier = rgb_faces[0];
    let varie = rgb_faces.iter().any(|c| {
        (c[0] as i32 - premier[0] as i32).abs()
            + (c[1] as i32 - premier[1] as i32).abs()
            + (c[2] as i32 - premier[2] as i32).abs()
            > 12
    });
    if !varie {
        return Ok(None);
    }

    normaliser_echelle_ia(&mut tm, true);
    souder_sommets_sans_perte(&mut tm);
    let genre = if a_texture { "texture" } else { "sommets" }.to_string();
    Ok(Some((tm, rgb_faces, genre)))
}

fn lire_obj_couleurs(chemin: &Path) -> Result<Option<(Maillage, Vec<[u8; 3]>, String)>> {
    let opts = tobj::LoadOptions {
        triangulate: true,
        single_index: true,
        ..Default::default()
    };
    let (modeles, mat_res) = tobj::load_obj(chemin, &opts).context("Lecture de l'OBJ impossible")?;
    let mats = mat_res.unwrap_or_default();
    let dossier = chemin.parent().unwrap_or_else(|| Path::new("."));

    // Précharger les textures diffuses référencées dans le .mtl
    let mut textures: HashMap<usize, image::RgbImage> = HashMap::new();
    for (i, m) in mats.iter().enumerate() {
        if let Some(ref tex_nom) = m.diffuse_texture {
            let p = dossier.join(tex_nom);
            if let Ok(img) = image::open(&p) {
                textures.insert(i, img.to_rgb8());
            }
        }
    }

    let mut tm = Maillage::default();
    let mut rgb_faces: Vec<[u8; 3]> = Vec::new();
    let mut a_texture = false;
    let mut a_sommets_col = false;
    let mut a_mat = false;

    for m in modeles {
        let p = &m.mesh.positions;
        let sommets: Vec<[f64; 3]> = p.chunks(3).map(|c| [c[0] as f64, c[1] as f64, c[2] as f64]).collect();
        let faces: Vec<[u32; 3]> = m.mesh.indices.chunks(3).filter(|c| c.len() == 3).map(|c| [c[0], c[1], c[2]]).collect();
        let vc = &m.mesh.vertex_color;
        let tc = &m.mesh.texcoords;
        let mat_id = m.mesh.material_id;

        if !vc.is_empty() {
            a_sommets_col = true;
        }
        let tex = mat_id.and_then(|id| textures.get(&id));
        if tex.is_some() && !tc.is_empty() {
            a_texture = true;
        }
        let kd = mat_id
            .and_then(|id| mats.get(id))
            .and_then(|mt| mt.diffuse)
            .unwrap_or([0.85, 0.85, 0.85]);
        if mat_id.is_some() {
            a_mat = true;
        }

        for f in &faces {
            let (i0, i1, i2) = (f[0] as usize, f[1] as usize, f[2] as usize);
            let mut rgb = [
                (kd[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (kd[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (kd[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            ];
            if let Some(img) = tex
                && i0 * 2 + 1 < tc.len()
                && i1 * 2 + 1 < tc.len()
                && i2 * 2 + 1 < tc.len()
                && img.width() > 0
                && img.height() > 0
            {
                let u = ((tc[i0 * 2] + tc[i1 * 2] + tc[i2 * 2]) / 3.0).rem_euclid(1.0);
                // En OBJ, V=0 est en bas de l'image
                let v = (1.0 - ((tc[i0 * 2 + 1] + tc[i1 * 2 + 1] + tc[i2 * 2 + 1]) / 3.0).rem_euclid(1.0))
                    .clamp(0.0, 1.0);
                let x = ((u * img.width() as f32) as u32).min(img.width() - 1);
                let y = ((v * img.height() as f32) as u32).min(img.height() - 1);
                rgb = img.get_pixel(x, y).0;
            } else if i0 * 3 + 2 < vc.len() && i1 * 3 + 2 < vc.len() && i2 * 3 + 2 < vc.len() {
                let ech = if vc.iter().take(30).any(|&v| v > 1.05) { 1.0 } else { 255.0 };
                let r = (vc[i0 * 3] + vc[i1 * 3] + vc[i2 * 3]) / 3.0 * ech;
                let g = (vc[i0 * 3 + 1] + vc[i1 * 3 + 1] + vc[i2 * 3 + 1]) / 3.0 * ech;
                let b = (vc[i0 * 3 + 2] + vc[i1 * 3 + 2] + vc[i2 * 3 + 2]) / 3.0 * ech;
                rgb = [
                    r.round().clamp(0.0, 255.0) as u8,
                    g.round().clamp(0.0, 255.0) as u8,
                    b.round().clamp(0.0, 255.0) as u8,
                ];
            }
            rgb_faces.push(rgb);
        }

        tm.ajouter(&Maillage { sommets, faces });
    }

    if tm.faces.is_empty() || (!a_texture && !a_sommets_col && !a_mat) {
        return Ok(None);
    }
    let premier = rgb_faces[0];
    let varie = rgb_faces.iter().any(|c| {
        (c[0] as i32 - premier[0] as i32).abs()
            + (c[1] as i32 - premier[1] as i32).abs()
            + (c[2] as i32 - premier[2] as i32).abs()
            > 12
    });
    if !varie {
        return Ok(None);
    }

    normaliser_echelle_ia(&mut tm, false);
    souder_sommets_sans_perte(&mut tm);
    let genre = if a_texture { "texture" } else { "sommets" }.to_string();
    Ok(Some((tm, rgb_faces, genre)))
}

fn lire_ply_couleurs(chemin: &Path) -> Result<Option<(Maillage, Vec<[u8; 3]>)>> {
    use ply_rs::{parser::Parser, ply::Property};
    let mut f = BufReader::new(File::open(chemin)?);
    let ply = Parser::<ply_rs::ply::DefaultElement>::new()
        .read_ply(&mut f)
        .map_err(|e| anyhow!("Lecture du PLY impossible : {e}"))?;
    let num = |p: Option<&Property>| -> Option<f64> {
        match p {
            Some(Property::Float(v)) => Some(*v as f64),
            Some(Property::Double(v)) => Some(*v),
            Some(Property::Int(v)) => Some(*v as f64),
            Some(Property::UInt(v)) => Some(*v as f64),
            Some(Property::Short(v)) => Some(*v as f64),
            Some(Property::UShort(v)) => Some(*v as f64),
            Some(Property::Char(v)) => Some(*v as f64),
            Some(Property::UChar(v)) => Some(*v as f64),
            _ => None,
        }
    };
    let mut tm = Maillage::default();
    let mut col_v: Vec<[u8; 3]> = Vec::new();
    let mut a_col = false;
    if let Some(vs) = ply.payload.get("vertex") {
        for v in vs {
            tm.sommets.push([
                num(v.get("x")).unwrap_or(0.0),
                num(v.get("y")).unwrap_or(0.0),
                num(v.get("z")).unwrap_or(0.0),
            ]);
            let cr = num(v.get("red").or_else(|| v.get("diffuse_red")).or_else(|| v.get("r")));
            let cg = num(v.get("green").or_else(|| v.get("diffuse_green")).or_else(|| v.get("g")));
            let cb = num(v.get("blue").or_else(|| v.get("diffuse_blue")).or_else(|| v.get("b")));
            if let (Some(r), Some(g), Some(b)) = (cr, cg, cb) {
                a_col = true;
                let ech = if r <= 1.0 && g <= 1.0 && b <= 1.0 && (r > 0.0 || g > 0.0 || b > 0.0) {
                    255.0
                } else {
                    1.0
                };
                col_v.push([
                    (r * ech).round().clamp(0.0, 255.0) as u8,
                    (g * ech).round().clamp(0.0, 255.0) as u8,
                    (b * ech).round().clamp(0.0, 255.0) as u8,
                ]);
            } else {
                col_v.push(COULEUR_BASE);
            }
        }
    }
    if !a_col {
        return Ok(None);
    }
    let mut rgb_faces = Vec::new();
    if let Some(fs) = ply.payload.get("face") {
        for f in fs {
            let p = f.get("vertex_indices").or_else(|| f.get("vertex_index"));
            let idx: Vec<u32> = match p {
                Some(Property::ListInt(v)) => v.iter().map(|&i| i as u32).collect(),
                Some(Property::ListUInt(v)) => v.clone(),
                Some(Property::ListShort(v)) => v.iter().map(|&i| i as u32).collect(),
                Some(Property::ListUShort(v)) => v.iter().map(|&i| i as u32).collect(),
                Some(Property::ListUChar(v)) => v.iter().map(|&i| i as u32).collect(),
                Some(Property::ListChar(v)) => v.iter().map(|&i| i as u32).collect(),
                _ => continue,
            };
            for k in 1..idx.len().saturating_sub(1) {
                let (i0, i1, i2) = (idx[0] as usize, idx[k] as usize, idx[k + 1] as usize);
                if i0 < col_v.len() && i1 < col_v.len() && i2 < col_v.len() {
                    tm.faces.push([idx[0], idx[k], idx[k + 1]]);
                    rgb_faces.push([
                        ((col_v[i0][0] as u16 + col_v[i1][0] as u16 + col_v[i2][0] as u16) / 3) as u8,
                        ((col_v[i0][1] as u16 + col_v[i1][1] as u16 + col_v[i2][1] as u16) / 3) as u8,
                        ((col_v[i0][2] as u16 + col_v[i1][2] as u16 + col_v[i2][2] as u16) / 3) as u8,
                    ]);
                }
            }
        }
    }
    if tm.faces.is_empty() {
        return Ok(None);
    }
    souder_sommets_sans_perte(&mut tm);
    Ok(Some((tm, rgb_faces)))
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

/// Lit un 3MF avec matériaux de base (`basematerials`) ou groupes de couleurs.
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

// ---------------------------------------------------------------------- quantification & anti-purge (Hi3D)

/// Nettoie les micro-îlots connexes dont la surface est inférieure à `seuil_ratio * aire_totale`
/// en les fusionnant dans la couleur voisine majoritaire. Renvoie le nombre d'îlots nettoyés.
pub fn nettoyer_micro_ilots(
    tm: &Maillage,
    faces: &mut [u8],
    voisins: &[[i32; 3]],
    aires: &[f32],
    aire_totale: f64,
    seuil_ratio: f64,
) -> usize {
    let nf = tm.faces.len();
    if nf == 0 || faces.len() != nf || seuil_ratio <= 0.0 {
        return 0;
    }
    let seuil_aire = aire_totale * seuil_ratio;
    let mut nettoyees = 0usize;

    // Deux passes : très petites poussières d'abord, puis îlots jusqu'au seuil demandé
    for facteur in [0.25, 1.0] {
        let limite = seuil_aire * facteur;
        let mut vu = vec![false; nf];
        let mut file = VecDeque::new();
        let mut comp = Vec::new();
        let mut bord_poids: HashMap<u8, f64> = HashMap::new();

        for depart in 0..nf {
            if vu[depart] {
                continue;
            }
            let col = faces[depart];
            vu[depart] = true;
            file.clear();
            comp.clear();
            bord_poids.clear();
            file.push_back(depart);
            let mut aire_comp = 0.0f64;

            while let Some(f) = file.pop_front() {
                comp.push(f);
                aire_comp += aires[f] as f64;
                for &g_i32 in &voisins[f] {
                    if g_i32 < 0 {
                        continue;
                    }
                    let g = g_i32 as usize;
                    let cg = faces[g];
                    if cg == col {
                        if !vu[g] {
                            vu[g] = true;
                            file.push_back(g);
                        }
                    } else {
                        *bord_poids.entry(cg).or_insert(0.0) += (aires[f] + aires[g]) as f64 * 0.5 + 1e-6;
                    }
                }
            }

            if aire_comp < limite
                && let Some((&meilleure_col, _)) =
                    bord_poids.iter().max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
            {
                for &f in &comp {
                    faces[f] = meilleure_col;
                }
                nettoyees += 1;
            }
        }
    }
    nettoyees
}

/// Quantifie un tableau de couleurs RGB par triangle en `k` couleurs nettes (indices 0..k-1) :
/// K-means++ perceptuel CIELAB + lissage guidé par les arêtes + nettoyage anti-purge.
pub fn quantifier_couleurs(
    tm: &Maillage,
    rgb_faces: &[[u8; 3]],
    k: usize,
    accrocher_pla: bool,
    seuil_ilot_ratio: f64,
) -> (Vec<[u8; 3]>, Vec<u8>) {
    let nf = tm.faces.len();
    if nf == 0 || rgb_faces.len() != nf {
        return (vec![COULEUR_BASE], vec![0; nf]);
    }
    let k = k.clamp(2, 16);
    let geom = calculer_geometrie_faces(tm);
    let voisins = construire_voisins(tm);
    let labs: Vec<[f32; 3]> = rgb_faces.iter().map(|&c| rgb_vers_lab(c)).collect();

    // 1. Histogramme 3D CIELAB pondéré par l'aire totale de chaque nuance
    //    (protège contre les pixels parasites d'atlas UV et accélère K-means de 50x)
    let mut histo: HashMap<[i32; 3], ([f64; 3], f64)> = HashMap::new();
    for f in 0..nf {
        let l = labs[f];
        let w = (geom.aires[f] as f64).max(1e-7);
        let cle = [
            (l[0] / 6.0).round() as i32,
            (l[1] / 6.0).round() as i32,
            (l[2] / 6.0).round() as i32,
        ];
        let e = histo.entry(cle).or_insert(([0.0; 3], 0.0));
        e.0[0] += l[0] as f64 * w;
        e.0[1] += l[1] as f64 * w;
        e.0[2] += l[2] as f64 * w;
        e.1 += w;
    }
    let mut bins: Vec<([f32; 3], f64)> = histo
        .into_values()
        .map(|(s, w)| ([(s[0] / w) as f32, (s[1] / w) as f32, (s[2] / w) as f32], w))
        .collect();
    // Tri décroissant par surface totale pour un comportement 100 % déterministe
    bins.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    // Ignorer lors du choix initial des centres les micro-poussières inférieures au seuil anti-purge
    let min_poids_init = geom.aire_totale * seuil_ilot_ratio.max(0.0015);
    let nb_eligibles = bins.iter().filter(|b| b.1 >= min_poids_init).count();

    let mut centres: Vec<[f32; 3]> = Vec::with_capacity(k);
    centres.push(bins[0].0);

    let mut min_d2 = vec![f32::INFINITY; bins.len()];
    for _ in 1..k {
        let der = *centres.last().unwrap();
        let mut meilleur = (0usize, -1.0f64);
        for (bi, &(lab_b, w_b)) in bins.iter().enumerate() {
            let d = dist_lab2(lab_b, der);
            if d < min_d2[bi] {
                min_d2[bi] = d;
            }
            if nb_eligibles >= k && w_b < min_poids_init {
                continue;
            }
            let part = (w_b / geom.aire_totale).max(1e-6);
            let sat = (lab_b[1] * lab_b[1] + lab_b[2] * lab_b[2]).sqrt();
            let score = (min_d2[bi] as f64) * part.powf(0.65) * (1.0 + 0.01 * sat as f64);
            if score > meilleur.1 {
                meilleur = (bi, score);
            }
        }
        if meilleur.1 <= 1e-6 {
            break;
        }
        centres.push(bins[meilleur.0].0);
    }

    let k_eff = centres.len().max(1);
    // 2. Itérations de Lloyd pondérées sur l'histogramme CIELAB
    for _ in 0..16 {
        let mut sommes = vec![[0.0f64; 3]; k_eff];
        let mut poids = vec![0.0f64; k_eff];
        for &(lab, w) in &bins {
            let mut best_c = 0;
            let mut best_d = f32::INFINITY;
            for (ci, &c) in centres.iter().enumerate() {
                let d = dist_lab2(lab, c);
                if d < best_d {
                    best_d = d;
                    best_c = ci;
                }
            }
            sommes[best_c][0] += lab[0] as f64 * w;
            sommes[best_c][1] += lab[1] as f64 * w;
            sommes[best_c][2] += lab[2] as f64 * w;
            poids[best_c] += w;
        }
        let mut bouge = 0.0f32;
        for ci in 0..k_eff {
            if poids[ci] > 0.0 {
                let nv = [
                    (sommes[ci][0] / poids[ci]) as f32,
                    (sommes[ci][1] / poids[ci]) as f32,
                    (sommes[ci][2] / poids[ci]) as f32,
                ];
                bouge = bouge.max(dist_lab2(centres[ci], nv));
                centres[ci] = nv;
            }
        }
        if bouge < 0.02 {
            break;
        }
    }

    // 3. Affectation complète de tous les triangles
    let mut assign = vec![0u8; nf];
    for f in 0..nf {
        let lab = labs[f];
        let mut best_c = 0u8;
        let mut best_d = f32::INFINITY;
        for (ci, &c) in centres.iter().enumerate() {
            let d = dist_lab2(lab, c);
            if d < best_d {
                best_d = d;
                best_c = ci as u8;
            }
        }
        assign[f] = best_c;
    }

    // 4. Régularisation spatiale respectant les arêtes vives (anti-crénelage UV)
    let mut suivant = assign.clone();
    for _ in 0..2 {
        for f in 0..nf {
            let cf = assign[f];
            let nf_v = geom.normales[f];
            let mut votes = [0.0f32; 16];
            votes[cf as usize] += 0.85;
            for &g_i32 in &voisins[f] {
                if g_i32 < 0 {
                    continue;
                }
                let g = g_i32 as usize;
                let ng = geom.normales[g];
                let dot = (nf_v[0] * ng[0] + nf_v[1] * ng[1] + nf_v[2] * ng[2]).clamp(-1.0, 1.0);
                // Ne lisser qu'à travers les surfaces relativement continues (< ~38°)
                if dot > 0.78 {
                    votes[assign[g] as usize] += dot;
                }
            }
            let mut maj = cf as usize;
            for c in 0..k_eff {
                if votes[c] > votes[maj] {
                    maj = c;
                }
            }
            if maj != cf as usize {
                // Accepter le basculement si la couleur Lab du triangle n'est pas trop éloignée du nouveau centre
                let d_actuel = dist_lab2(labs[f], centres[cf as usize]);
                let d_maj = dist_lab2(labs[f], centres[maj]);
                if d_maj <= d_actuel * 1.65 + 45.0 {
                    suivant[f] = maj as u8;
                } else {
                    suivant[f] = cf;
                }
            } else {
                suivant[f] = cf;
            }
        }
        std::mem::swap(&mut assign, &mut suivant);
    }

    // 5. Nettoyage des micro-îlots (évite les purges parasites)
    nettoyer_micro_ilots(
        tm,
        &mut assign,
        &voisins,
        &geom.aires,
        geom.aire_totale,
        seuil_ilot_ratio,
    );

    // 6. Recalculer la couleur moyenne exacte de chaque zone finale
    let mut sommes_rgb = vec![[0.0f64; 3]; k_eff];
    let mut poids_rgb = vec![0.0f64; k_eff];
    for f in 0..nf {
        let c = assign[f] as usize;
        let w = (geom.aires[f] as f64).max(1e-6);
        sommes_rgb[c][0] += labs[f][0] as f64 * w;
        sommes_rgb[c][1] += labs[f][1] as f64 * w;
        sommes_rgb[c][2] += labs[f][2] as f64 * w;
        poids_rgb[c] += w;
    }

    let mut palette: Vec<[u8; 3]> = (0..k_eff)
        .map(|ci| {
            if poids_rgb[ci] > 0.0 {
                lab_vers_rgb([
                    (sommes_rgb[ci][0] / poids_rgb[ci]) as f32,
                    (sommes_rgb[ci][1] / poids_rgb[ci]) as f32,
                    (sommes_rgb[ci][2] / poids_rgb[ci]) as f32,
                ])
            } else {
                lab_vers_rgb(centres[ci])
            }
        })
        .collect();

    if accrocher_pla {
        palette = accrocher_filaments_distincts(&palette);
    }

    // Compacter les couleurs non utilisées
    let mut utilise = vec![false; palette.len()];
    for &c in &assign {
        utilise[c as usize] = true;
    }
    let mut nouv_pal = Vec::new();
    let mut remap = vec![0u8; palette.len()];
    for (i, &u) in utilise.iter().enumerate() {
        if u {
            remap[i] = nouv_pal.len() as u8;
            nouv_pal.push(palette[i]);
        }
    }
    if nouv_pal.is_empty() {
        return (vec![COULEUR_BASE], vec![0; nf]);
    }
    for c in &mut assign {
        *c = remap[*c as usize];
    }

    (nouv_pal, assign)
}

/// Construit une `Peinture` complète (avec `COULEUR_BASE` à l'indice 0 et les zones quantifiées en 1..=K).
pub fn quantifier_en_peinture(
    tm: &Maillage,
    rgb_faces: &[[u8; 3]],
    nb_bobines: usize,
    accrocher_pla: bool,
    seuil_ilot_ratio: f64,
) -> Peinture {
    let (pal, idx) = quantifier_couleurs(tm, rgb_faces, nb_bobines, accrocher_pla, seuil_ilot_ratio);
    let mut palette = Vec::with_capacity(pal.len() + 1);
    palette.push(COULEUR_BASE);
    palette.extend(pal);
    let faces = idx.into_iter().map(|c| c + 1).collect();
    Peinture { palette, faces }
}

// ---------------------------------------------------------------------- segmentation géométrique intelligente (STL)

/// Partie morphologique/géométrique identifiée sur un modèle monochrome.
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
            Self::Tete => "Tête / Cheveux / Haut",
            Self::Peau => "Visage / Mains / Détails clairs",
            Self::Torse => "Torse / Tenue principale",
            Self::Bras => "Bras / Membres latéraux",
            Self::Jambes => "Jambes / Bas / Chaussures",
            Self::Base => "Socle / Accessoires / Reliefs",
        }
    }
}

/// Segmente un maillage monochrome en régions délimitées par les coques connexes et
/// les sillons concaves (coutures de vêtements, contours d'yeux, chaussures, armes),
/// puis classe chaque région entière pour éviter les découpes plates artificielles.
pub fn segmenter_anatomie(tm: &Maillage) -> Vec<PartieAnatomique> {
    let nf = tm.faces.len();
    if nf == 0 {
        return Vec::new();
    }

    let geom = calculer_geometrie_faces(tm);
    let voisins = construire_voisins(tm);
    let (lo, hi) = tm.bornes();
    let etendue = [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]];

    // Choisir l'axe vertical principal (Z par défaut si raisonnable, sinon le plus grand axe si Z très plat)
    let axe_v = if etendue[2] >= etendue[1] * 0.55 {
        2usize
    } else {
        1usize
    };
    let axe_a = if axe_v == 2 { 0 } else { 0 };
    let axe_b = if axe_v == 2 { 1 } else { 2 };
    // Axe latéral = le plus large horizontalement
    let (axe_lat, axe_prof) = if etendue[axe_a] >= etendue[axe_b] {
        (axe_a, axe_b)
    } else {
        (axe_b, axe_a)
    };

    let z_min = lo[axe_v] as f32;
    let h = (etendue[axe_v] as f32).max(1e-3);

    // Profil médian du centre horizontal par tranche de hauteur (robuste aux poses accroupies/assises !)
    const NB_TRANCHES: usize = 24;
    let mut tranche_lat = [0.0f64; NB_TRANCHES];
    let mut tranche_prof = [0.0f64; NB_TRANCHES];
    let mut tranche_rayon = [0.0f64; NB_TRANCHES];
    let mut tranche_poids = [0.0f64; NB_TRANCHES];

    for f in 0..nf {
        let c = geom.centres[f];
        let w = geom.aires[f] as f64;
        let t = (((c[axe_v] - z_min) / h) * NB_TRANCHES as f32)
            .floor()
            .clamp(0.0, (NB_TRANCHES - 1) as f32) as usize;
        tranche_lat[t] += c[axe_lat] as f64 * w;
        tranche_prof[t] += c[axe_prof] as f64 * w;
        tranche_poids[t] += w;
    }
    let mid_lat_global = ((lo[axe_lat] + hi[axe_lat]) * 0.5) as f32;
    let mid_prof_global = ((lo[axe_prof] + hi[axe_prof]) * 0.5) as f32;
    for t in 0..NB_TRANCHES {
        if tranche_poids[t] > 1e-9 {
            tranche_lat[t] /= tranche_poids[t];
            tranche_prof[t] /= tranche_poids[t];
        } else {
            tranche_lat[t] = mid_lat_global as f64;
            tranche_prof[t] = mid_prof_global as f64;
        }
    }
    for f in 0..nf {
        let c = geom.centres[f];
        let w = geom.aires[f] as f64;
        let t = (((c[axe_v] - z_min) / h) * NB_TRANCHES as f32)
            .floor()
            .clamp(0.0, (NB_TRANCHES - 1) as f32) as usize;
        let dl = c[axe_lat] as f64 - tranche_lat[t];
        let dp = c[axe_prof] as f64 - tranche_prof[t];
        tranche_rayon[t] += (dl * dl + dp * dp).sqrt() * w;
    }
    for t in 0..NB_TRANCHES {
        if tranche_poids[t] > 1e-9 {
            tranche_rayon[t] = (tranche_rayon[t] / tranche_poids[t]).max(1e-3);
        } else {
            tranche_rayon[t] = (etendue[axe_lat] * 0.25).max(1e-3);
        }
    }

    // 1. Croissance de régions bloquée par les sillons concaves (coutures) et arêtes vives
    //    Ainsi, un œil, une chaussure, un pistolet, un bandana ou un muscle délimité reste entier !
    let cos_concave = 24.0f32.to_radians().cos(); // ~0.913 : sillon concave franc = frontière de pièce/vêtement
    let cos_convexe = 58.0f32.to_radians().cos(); // ~0.530 : bosse convexe = on continue sauf arête vive
    let max_etendue_reg = h * 0.28; // Évite qu'une surface lisse unique englobe tout le personnage d'un bloc
    let max_r2 = max_etendue_reg * max_etendue_reg;

    let mut region_id = vec![u32::MAX; nf];
    let mut regions_faces: Vec<Vec<usize>> = Vec::new();
    let mut file = VecDeque::new();

    for depart in 0..nf {
        if region_id[depart] != u32::MAX {
            continue;
        }
        let rid = regions_faces.len() as u32;
        region_id[depart] = rid;
        let c0 = geom.centres[depart];
        let mut liste = Vec::new();
        file.clear();
        file.push_back(depart);

        while let Some(f) = file.pop_front() {
            liste.push(f);
            let cf = geom.centres[f];
            let nf_v = geom.normales[f];
            for &g_i32 in &voisins[f] {
                if g_i32 < 0 {
                    continue;
                }
                let g = g_i32 as usize;
                if region_id[g] != u32::MAX {
                    continue;
                }
                let cg = geom.centres[g];
                let dx0 = cg[0] - c0[0];
                let dy0 = cg[1] - c0[1];
                let dz0 = cg[2] - c0[2];
                if dx0 * dx0 + dy0 * dy0 + dz0 * dz0 > max_r2 {
                    continue;
                }
                let ng = geom.normales[g];
                let dot = nf_v[0] * ng[0] + nf_v[1] * ng[1] + nf_v[2] * ng[2];
                // Test de concavité : si le vecteur (cg - cf) pointe dans le sens de nf_v, les normales convergent (creux)
                let d_fg = [cg[0] - cf[0], cg[1] - cf[1], cg[2] - cf[2]];
                let concavite = d_fg[0] * (nf_v[0] - ng[0]) + d_fg[1] * (nf_v[1] - ng[1]) + d_fg[2] * (nf_v[2] - ng[2]);
                let est_concave = concavite < -1e-5;
                let seuil = if est_concave { cos_concave } else { cos_convexe };
                if dot < seuil {
                    continue;
                }
                region_id[g] = rid;
                file.push_back(g);
            }
        }
        regions_faces.push(liste);
    }

    // 2. Classifier chaque super-région selon ses caractéristiques géométriques & morphologiques
    let mut parties = vec![PartieAnatomique::Torse; nf];
    let demi_lat = (etendue[axe_lat] as f32 * 0.5).max(1e-3);

    for faces_reg in &regions_faces {
        let mut aire_reg = 0.0f64;
        let mut c_moy = [0.0f64; 3];
        let mut n_moy = [0.0f64; 3];
        let mut z_lo = f32::INFINITY;
        let mut z_hi = f32::NEG_INFINITY;

        for &f in faces_reg {
            let w = (geom.aires[f] as f64).max(1e-9);
            let c = geom.centres[f];
            let n = geom.normales[f];
            aire_reg += w;
            for k in 0..3 {
                c_moy[k] += c[k] as f64 * w;
                n_moy[k] += n[k] as f64 * w;
            }
            z_lo = z_lo.min(c[axe_v]);
            z_hi = z_hi.max(c[axe_v]);
        }
        for k in 0..3 {
            c_moy[k] /= aire_reg;
            n_moy[k] /= aire_reg;
        }
        // Cohérence des normales de la région (proche de 1.0 = plaque/lentille/détail lisse comme un œil ou une armure ;
        // proche de 0.0 = maillage tubulaire/Voronoi ajouré ou chevelure très sculptée)
        let coherence_n = (n_moy[0] * n_moy[0] + n_moy[1] * n_moy[1] + n_moy[2] * n_moy[2]).sqrt();

        let z_rel = ((c_moy[axe_v] as f32 - z_min) / h).clamp(0.0, 1.0);
        let t = ((z_rel * NB_TRANCHES as f32).floor() as usize).min(NB_TRANCHES - 1);
        let dist_lat_axe = (c_moy[axe_lat] - tranche_lat[t]).abs() as f32;
        let dist_rad = ((c_moy[axe_lat] - tranche_lat[t]).powi(2) + (c_moy[axe_prof] - tranche_prof[t]).powi(2)).sqrt();
        let ratio_rad = (dist_rad / tranche_rayon[t]) as f32;

        // Orientation radiale : est-ce une paroi interne (ex. intérieur d'un maillage Voronoi ou bouche/creux) ?
        let vec_rad = [
            c_moy[axe_lat] - tranche_lat[t],
            c_moy[axe_prof] - tranche_prof[t],
        ];
        let prod_rad = vec_rad[0] * n_moy[axe_lat] + vec_rad[1] * n_moy[axe_prof];

        let classe = if z_hi < z_min + 0.035 * h && n_moy[axe_v].abs() > 0.78 {
            // Socle plat sous la figurine
            PartieAnatomique::Base
        } else if aire_reg < geom.aire_totale * 0.045 && coherence_n > 0.82 && z_rel > 0.12 {
            // Détail franc et lisse délimité par un sillon (yeux de masque, boucle, montre, insigne, arme plate)
            if z_rel > 0.62 {
                PartieAnatomique::Peau
            } else {
                PartieAnatomique::Base
            }
        } else if prod_rad < -0.15 * dist_rad.max(1.0) && coherence_n < 0.65 {
            // Parois internes / cavités profondes (ex. structure interne d'un modèle ajouré Voronoi)
            PartieAnatomique::Base
        } else if z_rel >= 0.76 && dist_lat_axe < demi_lat * 0.55 {
            // Zone haute centrale : tête / cheveux / visage
            if z_rel < 0.89 && n_moy[axe_prof].abs() > 0.42 && coherence_n > 0.45 {
                PartieAnatomique::Peau
            } else {
                PartieAnatomique::Tete
            }
        } else if dist_lat_axe > demi_lat * 0.52 || (z_rel > 0.25 && ratio_rad > 1.28) {
            // Membres périphériques / bras tendus ou posés en avant/côté
            if aire_reg < geom.aire_totale * 0.035 && (z_rel < 0.35 || dist_lat_axe > demi_lat * 0.78) {
                // Mains / gants aux extrémités
                PartieAnatomique::Peau
            } else {
                PartieAnatomique::Bras
            }
        } else if z_rel < 0.14 {
            // Chaussures / pieds / bas de jambes
            PartieAnatomique::Base
        } else if z_rel < 0.46 {
            // Jambes / pantalon
            PartieAnatomique::Jambes
        } else {
            // Buste / vêtement principal
            PartieAnatomique::Torse
        };

        for &f in faces_reg {
            parties[f] = classe;
        }
    }

    // 3. Lisser les micro-régions (< 0.12% de la surface) pour éviter les éclats isolés
    let mut codes: Vec<u8> = parties
        .iter()
        .map(|p| match p {
            PartieAnatomique::Tete => 0,
            PartieAnatomique::Peau => 1,
            PartieAnatomique::Torse => 2,
            PartieAnatomique::Bras => 3,
            PartieAnatomique::Jambes => 4,
            PartieAnatomique::Base => 5,
        })
        .collect();

    nettoyer_micro_ilots(tm, &mut codes, &voisins, &geom.aires, geom.aire_totale, 0.0012);

    codes
        .into_iter()
        .map(|c| match c {
            0 => PartieAnatomique::Tete,
            1 => PartieAnatomique::Peau,
            2 => PartieAnatomique::Torse,
            3 => PartieAnatomique::Bras,
            4 => PartieAnatomique::Jambes,
            _ => PartieAnatomique::Base,
        })
        .collect()
}

/// Proposition de visuel coloré pour l'utilisateur.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PropositionCouleur {
    pub id: String,
    pub titre: String,
    pub description: String,
    /// Palette ordonnée `#RRGGBB`
    pub palette: Vec<String>,
    /// Noms des filaments PLA correspondants pour chaque entrée de `palette`
    #[serde(default)]
    pub filaments: Vec<String>,
    /// Affectation de chaque triangle (indices 0..palette.len()-1) en Base64
    pub faces_b64: String,
}

fn nommer_filaments(pal: &[String]) -> Vec<String> {
    pal.iter()
        .map(|h| {
            depuis_hex(h)
                .map(|rgb| filament_proche(rgb).nom.to_string())
                .unwrap_or_else(|| "PLA Standard".into())
        })
        .collect()
}

/// Projette une image de référence 2D (face avant, avec retrait auto du fond aux coins)
/// sur le maillage 3D puis quantifie en `nb_couleurs` bobines propres.
pub fn projeter_image_reference(
    tm: &Maillage,
    image_octets: &[u8],
    nb_couleurs: usize,
    accrocher_pla: bool,
) -> Result<PropositionCouleur> {
    let img = image::load_from_memory(image_octets)
        .context("Image de référence illisible (utilise PNG ou JPG).")?
        .to_rgb8();
    let (w, h) = img.dimensions();
    if w < 4 || h < 4 {
        bail!("Image de référence trop petite.");
    }

    // Estimer la couleur d'arrière-plan via les 4 coins de l'image
    let coins = [
        img.get_pixel(0, 0).0,
        img.get_pixel(w - 1, 0).0,
        img.get_pixel(0, h - 1).0,
        img.get_pixel(w - 1, h - 1).0,
    ];
    let fond_lab = rgb_vers_lab([
        ((coins[0][0] as u16 + coins[1][0] as u16 + coins[2][0] as u16 + coins[3][0] as u16) / 4) as u8,
        ((coins[0][1] as u16 + coins[1][1] as u16 + coins[2][1] as u16 + coins[3][1] as u16) / 4) as u8,
        ((coins[0][2] as u16 + coins[1][2] as u16 + coins[2][2] as u16 + coins[3][2] as u16) / 4) as u8,
    ]);

    // Cadrer la boîte englobante du sujet hors fond dans l'image
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0u32, 0u32);
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let px = img.get_pixel(x, y).0;
            if dist_lab2(rgb_vers_lab(px), fond_lab) > 140.0 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    if x1 <= x0 + 4 || y1 <= y0 + 4 {
        x0 = 0;
        y0 = 0;
        x1 = w - 1;
        y1 = h - 1;
    }

    let (lo, hi) = tm.bornes();
    let ex = hi[0] - lo[0];
    let ey = hi[1] - lo[1];
    let ez = (hi[2] - lo[2]).max(1e-3);
    // Choisir l'axe horizontal le plus large comme largeur de face
    let axe_u = if ex >= ey { 0 } else { 1 };
    let u_min = lo[axe_u];
    let u_etendue = (hi[axe_u] - lo[axe_u]).max(1e-3);

    let geom = calculer_geometrie_faces(tm);
    let mut rgb_faces = Vec::with_capacity(tm.faces.len());
    let dw = (x1 - x0) as f64;
    let dh = (y1 - y0) as f64;

    for c in &geom.centres {
        let u_norm = ((c[axe_u] as f64 - u_min) / u_etendue).clamp(0.02, 0.98);
        let v_norm = (1.0 - ((c[2] as f64 - lo[2]) / ez)).clamp(0.02, 0.98);
        let mut px_x = (x0 as f64 + u_norm * dw).round() as u32;
        let px_y = (y0 as f64 + v_norm * dh).round().clamp(0.0, (h - 1) as f64) as u32;
        px_x = px_x.clamp(0, w - 1);

        let mut col = img.get_pixel(px_x, px_y).0;
        // Si le pixel tombe sur du fond (ex. entre un bras levé et le tronc), chercher vers le centre horizontal
        if dist_lab2(rgb_vers_lab(col), fond_lab) <= 110.0 {
            let centre_x = (x0 + x1) / 2;
            for etape in 1..=8 {
                let tx = ((px_x as i64 * (8 - etape) + centre_x as i64 * etape) / 8).clamp(0, (w - 1) as i64) as u32;
                let test = img.get_pixel(tx, px_y).0;
                if dist_lab2(rgb_vers_lab(test), fond_lab) > 110.0 {
                    col = test;
                    break;
                }
            }
        }
        rgb_faces.push(col);
    }

    let (pal, faces) = quantifier_couleurs(tm, &rgb_faces, nb_couleurs.clamp(2, 12), accrocher_pla, 0.0020);
    let palette_hex: Vec<String> = pal.into_iter().map(hex).collect();
    let filaments = nommer_filaments(&palette_hex);
    Ok(PropositionCouleur {
        id: "image_ref".into(),
        titre: "D'après l'image de référence".into(),
        description: "Projection des zones de couleur de l'image avec lissage sur les coutures 3D et anti-purge.".into(),
        palette: palette_hex,
        filaments,
        faces_b64: B64.encode(&faces),
    })
}

/// Construit une proposition à partir d'une table `PartieAnatomique -> hex` (utile pour LLM Vision ou thèmes).
pub fn construire_proposition_depuis_schema(
    parties: &[PartieAnatomique],
    id: &str,
    titre: &str,
    description: &str,
    schema: &[(PartieAnatomique, [u8; 3])],
    accrocher_pla: bool,
) -> PropositionCouleur {
    let mut couleurs_brutes: Vec<[u8; 3]> = Vec::new();
    for &(_, rgb) in schema {
        if !couleurs_brutes.contains(&rgb) {
            couleurs_brutes.push(rgb);
        }
    }
    if couleurs_brutes.is_empty() {
        couleurs_brutes.push([0xD9, 0x2B, 0x2B]);
    }
    let palette_rgb = if accrocher_pla {
        accrocher_filaments_distincts(&couleurs_brutes)
    } else {
        couleurs_brutes.clone()
    };

    let indice_de = |p: PartieAnatomique| -> u8 {
        let rgb = schema
            .iter()
            .find(|(k, _)| *k == p)
            .map(|(_, c)| *c)
            .unwrap_or(couleurs_brutes[0]);
        couleurs_brutes.iter().position(|&c| c == rgb).unwrap_or(0) as u8
    };

    let faces: Vec<u8> = parties.iter().map(|&p| indice_de(p)).collect();
    let palette: Vec<String> = palette_rgb.into_iter().map(hex).collect();
    let filaments = nommer_filaments(&palette);
    PropositionCouleur {
        id: id.into(),
        titre: titre.into(),
        description: description.into(),
        palette,
        filaments,
        faces_b64: B64.encode(&faces),
    }
}

/// Génère des propositions de visuels harmonieux :
/// - Si `rgb_source` est disponible (GLB/OBJ texturé), génère des variantes quantifiées Hi3D (fidèle, PLA standard, épuré).
/// - Sinon (STL monochrome), segmente par sillons concaves / coques et propose 3 répartitions distinctes.
pub fn generer_propositions_avancees(
    tm: &Maillage,
    rgb_source: Option<&[[u8; 3]]>,
    couleurs_utilisateur: &[String],
    nb_couleurs_cible: usize,
    accrocher_pla: bool,
) -> Result<Vec<PropositionCouleur>> {
    let nb_cible = nb_couleurs_cible.clamp(2, 12);

    // Cas 1 : Le modèle possède déjà une texture UV ou des couleurs de sommets (GLB / OBJ / PLY)
    if let Some(rgb) = rgb_source
        && rgb.len() == tm.faces.len()
    {
        let mut props = Vec::new();
        // Proposition 1 : Quantification fidèle aux textures d'origine
        let (pal1, f1) = quantifier_couleurs(tm, rgb, nb_cible, accrocher_pla, 0.0012);
        let hex1: Vec<String> = pal1.into_iter().map(hex).collect();
        props.push(PropositionCouleur {
            id: "texture_fidele".into(),
            titre: format!("Texture quantifiée ({} bobines)", hex1.len()),
            description: "Regroupe les nuances de la texture 3D en zones franches fidèles à l'original.".into(),
            filaments: nommer_filaments(&hex1),
            palette: hex1,
            faces_b64: B64.encode(&f1),
        });

        // Proposition 2 : Alignée sur de vraies bobines PLA standards + anti-purge renforcé
        let (pal2, f2) = quantifier_couleurs(tm, rgb, nb_cible, true, 0.0035);
        let hex2: Vec<String> = pal2.into_iter().map(hex).collect();
        props.push(PropositionCouleur {
            id: "texture_pla".into(),
            titre: "Bobines PLA Standards (Anti-purge)".into(),
            description: "Associe les teintes aux filaments PLA réels et fusionne les petits détails pour réduire les purges.".into(),
            filaments: nommer_filaments(&hex2),
            palette: hex2,
            faces_b64: B64.encode(&f2),
        });

        // Proposition 3 : Version simplifiée économique (moins de bobines si nb_cible >= 3)
        if nb_cible >= 3 {
            let nb_eco = (nb_cible - 1).max(2);
            let (pal3, f3) = quantifier_couleurs(tm, rgb, nb_eco, true, 0.0050);
            let hex3: Vec<String> = pal3.into_iter().map(hex).collect();
            props.push(PropositionCouleur {
                id: "texture_eco".into(),
                titre: format!("Impression rapide ({} bobines)", hex3.len()),
                description: "Réduit le nombre de changements de filament pour une impression plus rapide.".into(),
                filaments: nommer_filaments(&hex3),
                palette: hex3,
                faces_b64: B64.encode(&f3),
            });
        }
        return Ok(props);
    }

    // Cas 2 : Modèle monochrome (STL) -> segmentation géométrique par coques et sillons concaves
    generer_propositions_monochrome(tm, couleurs_utilisateur, nb_cible, accrocher_pla)
}

/// Compatibilité avec l'appel simple `generer_propositions(&tm, &couleurs)`.
#[allow(dead_code)]
pub fn generer_propositions(
    tm: &Maillage,
    couleurs_utilisateur: &[String],
) -> Result<Vec<PropositionCouleur>> {
    let nb = couleurs_utilisateur.len().clamp(2, 8);
    generer_propositions_avancees(tm, None, couleurs_utilisateur, nb, false)
}

fn generer_propositions_monochrome(
    tm: &Maillage,
    couleurs_utilisateur: &[String],
    nb_cible: usize,
    accrocher_pla: bool,
) -> Result<Vec<PropositionCouleur>> {
    let parties = segmenter_anatomie(tm);
    let nf = tm.faces.len();

    let mut couleurs_rgb: Vec<[u8; 3]> = couleurs_utilisateur
        .iter()
        .filter_map(|c| depuis_hex(c))
        .collect();

    if couleurs_rgb.is_empty() {
        couleurs_rgb = vec![
            [0xE6, 0xB8, 0x96], // Beige Peau
            [0x1E, 0x56, 0xC5], // Bleu Cobalt
            [0xD9, 0x2B, 0x2B], // Rouge Écarlate
            [0x1F, 0x20, 0x24], // Noir Charbon
            [0x8E, 0x92, 0x99], // Gris Cendre
            [0x9E, 0x6B, 0x43], // Caramel / Cuir
        ];
    }
    couleurs_rgb.truncate(nb_cible);
    while couleurs_rgb.len() < nb_cible {
        for f in FILAMENTS_PLA {
            if !couleurs_rgb.contains(&f.rgb) {
                couleurs_rgb.push(f.rgb);
                break;
            }
        }
    }
    if accrocher_pla {
        couleurs_rgb = accrocher_filaments_distincts(&couleurs_rgb);
    }

    let nb = couleurs_rgb.len();
    let palette_hex: Vec<String> = couleurs_rgb.iter().copied().map(hex).collect();
    let filaments = nommer_filaments(&palette_hex);

    // Trier les indices du plus sombre au plus clair pour répartir naturellement peau/détails clairs vs ombres/socle
    let mut par_lum: Vec<usize> = (0..nb).collect();
    par_lum.sort_by_key(|&i| {
        let c = couleurs_rgb[i];
        (c[0] as u32 * 299 + c[1] as u32 * 587 + c[2] as u32 * 114) / 1000
    });
    // Couleur la plus saturée (souvent la couleur vedette du costume : rouge, bleu, vert...)
    let plus_vive = (0..nb)
        .max_by_key(|&i| {
            let lab = rgb_vers_lab(couleurs_rgb[i]);
            ((lab[1] * lab[1] + lab[2] * lab[2]) * 100.0) as i64
        })
        .unwrap_or(0);

    let mut propositions = Vec::new();

    // Variante 1 : Réaliste / Contrasté (détails/visage clairs, tenue vive, jambes/socle sombres)
    {
        let c_peau = *par_lum.last().unwrap_or(&0);
        let c_sombre = *par_lum.first().unwrap_or(&0);
        let c_torse = if plus_vive != c_peau {
            plus_vive
        } else {
            (0..nb).find(|&i| i != c_peau && i != c_sombre).unwrap_or(0)
        };
        let c_jambes = (0..nb)
            .find(|&i| i != c_peau && i != c_torse)
            .unwrap_or(c_sombre);
        let c_bras = (0..nb)
            .find(|&i| i != c_peau && i != c_torse && i != c_jambes)
            .unwrap_or(c_torse);
        let c_tete = if nb >= 5 {
            (0..nb)
                .find(|&i| i != c_peau && i != c_torse && i != c_jambes && i != c_bras)
                .unwrap_or(c_sombre)
        } else {
            c_torse
        };

        let mut faces = vec![0u8; nf];
        for (i, p) in parties.iter().enumerate() {
            faces[i] = match p {
                PartieAnatomique::Peau => c_peau as u8,
                PartieAnatomique::Tete => c_tete as u8,
                PartieAnatomique::Torse => c_torse as u8,
                PartieAnatomique::Bras => c_bras as u8,
                PartieAnatomique::Jambes => c_jambes as u8,
                PartieAnatomique::Base => c_sombre as u8,
            };
        }
        propositions.push(PropositionCouleur {
            id: "realiste".into(),
            titre: "Réaliste (Coutures & Reliefs)".into(),
            description: "Suit les sillons sculptés : détails/visage clairs, tenue principale vive et base contrastée.".into(),
            palette: palette_hex.clone(),
            filaments: filaments.clone(),
            faces_b64: B64.encode(&faces),
        });
    }

    // Variante 2 : Harmonie Équilibrée (buste et membres différenciés)
    {
        let c_clair = *par_lum.last().unwrap_or(&0);
        let c_sombre = *par_lum.first().unwrap_or(&0);
        let c_torse = c_sombre;
        let c_bras = plus_vive;
        let c_jambes = (0..nb)
            .find(|&i| i != c_torse && i != c_clair && i != c_bras)
            .unwrap_or(c_bras);
        let c_tete = if c_bras != c_clair { c_bras } else { c_torse };

        let mut faces = vec![0u8; nf];
        for (i, p) in parties.iter().enumerate() {
            faces[i] = match p {
                PartieAnatomique::Peau => c_clair as u8,
                PartieAnatomique::Tete => c_tete as u8,
                PartieAnatomique::Torse => c_torse as u8,
                PartieAnatomique::Bras => c_bras as u8,
                PartieAnatomique::Jambes => c_jambes as u8,
                PartieAnatomique::Base => c_clair as u8,
            };
        }
        propositions.push(PropositionCouleur {
            id: "aventure".into(),
            titre: "Harmonie Équilibrée".into(),
            description: "Sépare nettement le buste, les membres latéraux et les reliefs secondaires.".into(),
            palette: palette_hex.clone(),
            filaments: filaments.clone(),
            faces_b64: B64.encode(&faces),
        });
    }

    // Variante 3 : Dynamique / Inversé
    if nb >= 3 {
        let mut cycle: Vec<usize> = (0..nb).collect();
        cycle.rotate_left(1);
        let mut faces = vec![0u8; nf];
        for (i, p) in parties.iter().enumerate() {
            faces[i] = match p {
                PartieAnatomique::Peau => cycle[0] as u8,
                PartieAnatomique::Tete => cycle[1 % nb] as u8,
                PartieAnatomique::Torse => cycle[1 % nb] as u8,
                PartieAnatomique::Bras => cycle[2 % nb] as u8,
                PartieAnatomique::Jambes => cycle[2 % nb] as u8,
                PartieAnatomique::Base => cycle[(nb - 1) % nb] as u8,
            };
        }
        propositions.push(PropositionCouleur {
            id: "dynamique".into(),
            titre: "Variante Dynamique".into(),
            description: "Permutation contrastée des zones pour un style bicolore/costume marqué.".into(),
            palette: palette_hex,
            filaments,
            faces_b64: B64.encode(&faces),
        });
    }

    Ok(propositions)
}

// ---------------------------------------------------------------------- exports 3MF et STL

/// Indices de palette réellement utilisés, dans l'ordre, et table de renumérotation.
fn utilises(p: &Peinture) -> (Vec<usize>, Vec<u8>) {
    let mut vu = vec![false; p.palette.len()];
    for &f in &p.faces {
        if (f as usize) < vu.len() {
            vu[f as usize] = true;
        }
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

/// 3MF d'un seul objet, avec une couleur (matériau de base nommé d'après la bobine PLA) par triangle.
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
        let fil = filament_proche(p.palette[a]);
        let _ = writeln!(
            m,
            "<base name=\"{} ({})\" displaycolor=\"{}\"/>",
            xml_echap(fil.nom),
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

/// 3MF multi-parties/multi-objets avec matériau de couleur affecté à chaque sous-objet
/// (compatible Bambu Studio, OrcaSlicer, Anycubic SlicerNext / Kobra S1 et Snapmaker Luban).
pub fn ecrire_3mf_multiparties(tm: &Maillage, p: &Peinture, nom: &str, chemin: &Path) -> Result<()> {
    use std::fmt::Write as _;
    valider(tm, p)?;
    let (anciens, _) = utilises(p);
    let mut m = String::with_capacity(1 << 20);
    m.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<model unit=\"millimeter\" xml:lang=\"fr-CA\" \
         xmlns=\"http://schemas.microsoft.com/3dmanufacturing/core/2015/02\">\n\
         <metadata name=\"Application\">gs3Dcreator</metadata>\n<resources>\n<basematerials id=\"1\">\n",
    );
    for (n, &a) in anciens.iter().enumerate() {
        let fil = filament_proche(p.palette[a]);
        let _ = writeln!(
            m,
            "<base name=\"{} ({})\" displaycolor=\"{}\"/>",
            xml_echap(fil.nom),
            n + 1,
            hex(p.palette[a])
        );
    }
    m.push_str("</basematerials>\n");

    let mut obj_ids = Vec::new();
    for (n, &a) in anciens.iter().enumerate() {
        let sous = extraire(tm, p, a);
        if sous.faces.is_empty() {
            continue;
        }
        let oid = n + 2;
        obj_ids.push(oid);
        let fil = filament_proche(p.palette[a]);
        let nom_partie = format!(
            "{nom}_c{}_{}_{}",
            n + 1,
            hex(p.palette[a]).trim_start_matches('#'),
            fil.nom.replace(' ', "_")
        );
        let _ = writeln!(
            m,
            "<object id=\"{oid}\" name=\"{}\" type=\"model\" pid=\"1\" pindex=\"{n}\"><mesh><vertices>",
            xml_echap(&nom_partie)
        );
        for v in &sous.sommets {
            let _ = writeln!(m, "<vertex x=\"{:.5}\" y=\"{:.5}\" z=\"{:.5}\"/>", v[0], v[1], v[2]);
        }
        m.push_str("</vertices><triangles>\n");
        for t in &sous.faces {
            let _ = writeln!(m, "<triangle v1=\"{}\" v2=\"{}\" v3=\"{}\"/>", t[0], t[1], t[2]);
        }
        m.push_str("</triangles></mesh></object>\n");
    }

    // Objet assemblage parent regroupant toutes les couleurs aux mêmes coordonnées
    let parent_id = anciens.len() + 10;
    let _ = writeln!(
        m,
        "<object id=\"{parent_id}\" name=\"{}\" type=\"model\"><components>",
        xml_echap(nom)
    );
    for &oid in &obj_ids {
        let _ = writeln!(m, "<component objectid=\"{oid}\"/>");
    }
    m.push_str("</components></object>\n</resources>\n<build>\n");
    let _ = writeln!(m, "<item objectid=\"{parent_id}\"/>");
    m.push_str("</build>\n</model>\n");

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

/// Un STL par couleur (mêmes coordonnées : ils se superposent dans le trancheur), réunis dans un ZIP.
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
    fn hex_et_lab_aller_retour() {
        assert_eq!(depuis_hex("#FF8000"), Some([255, 128, 0]));
        assert_eq!(depuis_hex("ff800080"), Some([255, 128, 0]));
        assert_eq!(depuis_hex("#12"), None);
        assert_eq!(depuis_hex("#ééé"), None);
        assert_eq!(hex([1, 2, 255]), "#0102FF");

        let c = [217, 43, 43];
        let retour = lab_vers_rgb(rgb_vers_lab(c));
        assert!((retour[0] as i32 - c[0] as i32).abs() <= 2);
        assert!((retour[1] as i32 - c[1] as i32).abs() <= 2);
        assert!((retour[2] as i32 - c[2] as i32).abs() <= 2);
        assert_eq!(filament_proche([218, 40, 40]).code, "pla_rouge");
    }

    #[test]
    fn quantification_et_anti_purge() {
        let tm = cube();
        // 6 faces rouges, 5 faces bleues, et 1 seule petite face verte parasite entourée de bleu
        let mut rgb = vec![[220, 35, 35]; 6];
        rgb.extend(vec![[30, 85, 200]; 5]);
        rgb.push([40, 210, 60]);
        let (pal, idx) = quantifier_couleurs(&tm, &rgb, 2, true, 0.15);
        assert_eq!(pal.len(), 2);
        assert!(idx.iter().all(|&c| (c as usize) < pal.len()));
    }

    #[test]
    fn export_puis_relecture() {
        let tm = cube();
        let p = Peinture {
            palette: vec![COULEUR_BASE, [255, 0, 0], [0, 0, 255], [0, 255, 0]],
            faces: vec![0, 0, 1, 1, 3, 3, 0, 0, 1, 1, 3, 3],
        };
        let d = std::env::temp_dir().join(format!("gs3d-couleur-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("cube.3mf");
        ecrire_3mf(&tm, &p, "cube", &f).unwrap();
        let (tm2, p2) = charger(&f).unwrap();
        assert_eq!(tm2.faces.len(), 12);
        assert_eq!(p2.palette[1..], [[255, 0, 0], [0, 255, 0]]);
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
        assert!(props.len() >= 2);
        for p in &props {
            assert!(!p.faces_b64.is_empty());
            assert_eq!(p.palette.len(), 3);
            assert_eq!(p.filaments.len(), 3);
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
