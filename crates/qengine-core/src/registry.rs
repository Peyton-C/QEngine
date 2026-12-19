//! The device family and product registries in scripts/build_scripts/registry,
//! the same rows new_instance.sh reads.
//!
//! A copy is compiled in so the CLI still answers on a host that has only the
//! binary, but a checkout's own files win: they are what its builders use.

use crate::error::{Error, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

const FAMILIES: &str = include_str!("../../../scripts/build_scripts/registry/families.txt");
const PRODUCTS: &str = include_str!("../../../scripts/build_scripts/registry/products.txt");

pub const FAMILIES_PATH: &str = "scripts/build_scripts/registry/families.txt";
pub const PRODUCTS_PATH: &str = "scripts/build_scripts/registry/products.txt";

#[derive(Debug, Clone, Serialize)]
pub struct Family {
    pub family: String,
    pub arch: String,
    /// All must exist; each is a list of alternatives.
    pub markers: Vec<Vec<String>>,
    pub builder: String,
    pub disk_layout: String,
    pub data_image: String,
    /// (make_disk.sh family, image name), for a third drive.
    pub extra_disk: Option<(String, String)>,
    pub default_product: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Product {
    pub code: String,
    pub family: String,
    pub arch: String,
    pub soc: String,
    pub signed: String,
    pub displays: u32,
    pub name: String,
    pub image_prefixes: Vec<String>,
    /// Releases booted as this code, as the README's ranges.
    pub booted: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Registry {
    pub families: Vec<Family>,
    pub products: Vec<Product>,
    /// Where the rows came from: a checkout's files, or the copy built in.
    pub source: RegistrySource,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegistrySource {
    pub families: Option<PathBuf>,
    pub products: Option<PathBuf>,
}

fn rows(text: &str) -> impl Iterator<Item = (usize, Vec<&str>)> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.starts_with('#') && !l.is_empty())
        .map(|(i, l)| (i + 1, l.split('|').collect()))
}

fn bad(file: &str, line: usize, msg: &str) -> Error {
    Error::internal("registry_invalid", format!("{file} line {line}: {msg}"))
}

pub fn parse_families(text: &str, file: &str) -> Result<Vec<Family>> {
    let mut out = Vec::new();
    for (line, f) in rows(text) {
        if f.len() != 8 {
            return Err(bad(file, line, "expected 8 fields"));
        }
        let extra_disk = match f[6] {
            "-" => None,
            spec => {
                let (layout, image) = spec
                    .split_once(':')
                    .ok_or_else(|| bad(file, line, "extra disk is not layout:image"))?;
                Some((layout.to_string(), image.to_string()))
            }
        };
        out.push(Family {
            family: f[0].to_string(),
            arch: f[1].to_string(),
            markers: f[2]
                .split(' ')
                .filter(|m| !m.is_empty())
                .map(|m| m.split(',').map(str::to_string).collect())
                .collect(),
            builder: f[3].to_string(),
            disk_layout: f[4].to_string(),
            data_image: f[5].to_string(),
            extra_disk,
            default_product: f[7].to_string(),
        });
    }
    Ok(out)
}

pub fn parse_products(text: &str, file: &str) -> Result<Vec<Product>> {
    let mut out = Vec::new();
    for (line, f) in rows(text) {
        if f.len() != 9 {
            return Err(bad(file, line, "expected 9 fields"));
        }
        let list = |s: &str| -> Vec<String> {
            s.split(',')
                .filter(|v| !v.is_empty() && *v != "-")
                .map(str::to_string)
                .collect()
        };
        out.push(Product {
            code: f[0].to_string(),
            family: f[1].to_string(),
            arch: f[2].to_string(),
            soc: f[3].to_string(),
            signed: f[4].to_string(),
            displays: f[5].parse().map_err(|_| bad(file, line, "displays is not a number"))?,
            name: f[6].to_string(),
            image_prefixes: list(f[7]),
            booted: list(f[8]),
        });
    }
    Ok(out)
}

impl Registry {
    /// The registry for a checkout, or the built-in copy without one.
    pub fn load(root: Option<&Path>) -> Result<Registry> {
        let read = |rel: &str, builtin: &'static str| -> Result<(String, Option<PathBuf>)> {
            if let Some(root) = root {
                let path = root.join(rel);
                if path.is_file() {
                    let text = std::fs::read_to_string(&path).map_err(|e| Error::io("reading", &path, e))?;
                    return Ok((text, Some(path)));
                }
            }
            Ok((builtin.to_string(), None))
        };
        let (families_text, families_path) = read(FAMILIES_PATH, FAMILIES)?;
        let (products_text, products_path) = read(PRODUCTS_PATH, PRODUCTS)?;
        let registry = Registry {
            families: parse_families(&families_text, FAMILIES_PATH)?,
            products: parse_products(&products_text, PRODUCTS_PATH)?,
            source: RegistrySource {
                families: families_path,
                products: products_path,
            },
        };
        registry.check()?;
        Ok(registry)
    }

    /// Every product names a family row, and codes are unique.
    fn check(&self) -> Result<()> {
        for (i, p) in self.products.iter().enumerate() {
            if self.products[..i].iter().any(|q| q.code == p.code) {
                return Err(Error::internal(
                    "registry_invalid",
                    format!("product {} is listed twice", p.code),
                ));
            }
            if self.family(&p.family, &p.arch).is_none() {
                return Err(Error::internal(
                    "registry_invalid",
                    format!(
                        "product {} names {} on {}, which has no family row",
                        p.code, p.family, p.arch
                    ),
                ));
            }
        }
        Ok(())
    }

    pub fn family(&self, family: &str, arch: &str) -> Option<&Family> {
        self.families.iter().find(|f| f.family == family && f.arch == arch)
    }

    pub fn family_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.families.iter().map(|f| f.family.as_str()).collect();
        names.sort();
        names.dedup();
        names
    }

    pub fn product(&self, code: &str) -> Option<&Product> {
        self.products.iter().find(|p| p.code == code)
    }

    /// Products whose update files are named with a prefix of this file name,
    /// the longest prefix only, so PRIME4G2 does not also suggest PRIME4.
    pub fn products_for_filename(&self, filename: &str) -> Vec<&Product> {
        let name = filename.to_ascii_lowercase();
        let mut best = 0;
        let mut found = Vec::new();
        for p in &self.products {
            for prefix in &p.image_prefixes {
                let prefix = prefix.to_ascii_lowercase();
                if !name.starts_with(&prefix) || prefix.len() < best {
                    continue;
                }
                if prefix.len() > best {
                    best = prefix.len();
                    found.clear();
                }
                if !found.iter().any(|q: &&Product| q.code == p.code) {
                    found.push(p);
                }
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_registry_parses() {
        let r = Registry::load(None).unwrap();
        assert_eq!(r.family("engine", "arm64").unwrap().default_product, "RMZ2");
        assert_eq!(
            r.family("engine", "armhf").unwrap().markers,
            vec![vec!["/usr/Engine", "/usr/JP07/JP07"]]
        );
        assert_eq!(
            r.family("drummodule", "armhf").unwrap().extra_disk,
            Some(("internal-sd".into(), "sdcard.img".into()))
        );
        assert_eq!(r.product("JP22").unwrap().displays, 3);
        assert_eq!(r.product("JP24").unwrap().arch, "arm64");
    }

    #[test]
    fn filename_hints_prefer_longest_prefix() {
        let r = Registry::load(None).unwrap();
        let codes = |f: &str| {
            r.products_for_filename(f)
                .iter()
                .map(|p| p.code.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(codes("PRIME4G2-5.3.0-Update.img"), vec!["JP24"]);
        assert_eq!(codes("PRIME4-5.3.0-Update.img"), vec!["JC11"]);
        assert_eq!(codes("prime4plus-5.3.0-Update.img"), vec!["JC11S"]);
        assert_eq!(
            codes("HeadRush Flex Prime 5.2.0 Firmware Updater - Mac.zip"),
            vec!["HG12"]
        );
        assert!(codes("MPC-3.10.0-Update.img").len() > 5);
        assert!(codes("unknown.img").is_empty());
    }
}
