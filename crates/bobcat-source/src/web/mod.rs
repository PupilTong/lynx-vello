//! Decoder for the Lynx **web** binary template (`.web.bundle`).

mod config;
pub mod css_property;
pub mod error;
mod reader;
mod sections;
pub mod style_info;

use std::collections::BTreeMap;

use bobcat_core::PageConfig;
pub use error::DecodeError;
use reader::Reader;
pub use style_info::{StyleInfo, StyleInfoMap};

pub const MAGIC_0: u32 = 0x4152_4453;
pub const MAGIC_1: u32 = 0x464F_5257;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum SectionLabel {
    Manifest = 1,
    StyleInfo = 2,
    LepusCode = 3,
    CustomSections = 4,
    ElementTemplates = 5,
    Configurations = 6,
    CustomSectionsStyleInfo = 7,
    ModuleBytecode = 8,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ModuleSections {
    Refuse,
    Accept(crate::BytecodeBundles),
}

const MODULE_BYTECODE: &str = "ModuleBytecode";

fn module_bytecode(
    content: &[u8],
    modules: ModuleSections,
) -> Result<BTreeMap<&str, &[u8]>, DecodeError> {
    match modules {
        ModuleSections::Refuse => Err(DecodeError::ModuleBytecodeRefused),
        ModuleSections::Accept(_) => sections::decode_module_map(content, MODULE_BYTECODE),
    }
}

#[derive(Debug, Default)]
#[non_exhaustive]
pub struct WebTemplate {
    pub version: u32,
    pub config: serde_json::Map<String, serde_json::Value>,
    pub lepus_code: BTreeMap<String, String>,
    pub manifest: BTreeMap<String, String>,
    pub custom_sections: Option<serde_json::Value>,
    pub style_info: Option<StyleInfo>,
    pub custom_sections_style_info: BTreeMap<String, StyleInfo>,
    pub element_templates: Option<Vec<u8>>,
}

impl WebTemplate {
    #[must_use]
    pub fn config_str(&self, key: &str) -> Option<&str> {
        self.config.get(key).and_then(serde_json::Value::as_str)
    }

    #[must_use]
    pub fn config_flag(&self, key: &str) -> bool {
        self.config_str(key) == Some("true")
    }
}

pub fn decode(bytes: &[u8]) -> Result<WebTemplate, DecodeError> {
    let sections = Sections::<serde_json::Map<String, serde_json::Value>>::decode(
        bytes,
        ModuleSections::Refuse,
    )?;
    let owned = |map: &BTreeMap<&str, &str>| -> BTreeMap<String, String> {
        map.iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    };
    let style_info = sections
        .style_info
        .map(style_info::decode_style_info)
        .transpose()?;
    let custom_sections_style_info = match sections.custom_sections_style_info {
        Some(bytes) => style_info::decode_style_info_map(bytes)?
            .name_to_style_info
            .into_iter()
            .collect(),
        None => BTreeMap::new(),
    };
    Ok(WebTemplate {
        version: sections.version,
        config: sections.config.unwrap_or_default(),
        lepus_code: owned(&sections.lepus_code),
        manifest: owned(&sections.manifest),
        custom_sections: sections.custom_sections,
        style_info,
        custom_sections_style_info,
        element_templates: sections.element_templates.map(<[u8]>::to_vec),
    })
}

#[derive(Debug)]
#[expect(
    clippy::struct_field_names,
    reason = "one field per section, named as `WebTemplate` names it"
)]
pub(crate) struct Sections<'a, C> {
    pub(crate) version: u32,
    pub(crate) config: Option<C>,
    pub(crate) lepus_code: BTreeMap<&'a str, &'a str>,
    pub(crate) manifest: BTreeMap<&'a str, &'a str>,
    pub(crate) custom_sections: Option<serde_json::Value>,
    pub(crate) style_info: Option<&'a [u8]>,
    pub(crate) custom_sections_style_info: Option<&'a [u8]>,
    pub(crate) element_templates: Option<&'a [u8]>,
    pub(crate) module_bytecode: BTreeMap<&'a str, &'a [u8]>,
}

pub(crate) trait ReadConfig: Sized {
    fn read(text: &str) -> Result<Option<Self>, serde_json::Error>;
}

impl ReadConfig for serde_json::Map<String, serde_json::Value> {
    fn read(text: &str) -> Result<Option<Self>, serde_json::Error> {
        Ok(match serde_json::from_str(text)? {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        })
    }
}

impl ReadConfig for PageConfig {
    fn read(text: &str) -> Result<Option<Self>, serde_json::Error> {
        config::page_config(text)
    }
}

impl<'a, C: ReadConfig> Sections<'a, C> {
    pub(crate) fn decode(bytes: &'a [u8], modules: ModuleSections) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(bytes);

        let magic0 = reader.read_u32()?;
        let magic1 = reader.read_u32()?;
        if magic0 != MAGIC_0 || magic1 != MAGIC_1 {
            return Err(DecodeError::BadMagic { magic0, magic1 });
        }

        let version = reader.read_u32()?;
        if version > 1 {
            return Err(DecodeError::UnsupportedVersion(version));
        }

        let mut sections = Self {
            version,
            config: None,
            lepus_code: BTreeMap::new(),
            manifest: BTreeMap::new(),
            custom_sections: None,
            style_info: None,
            custom_sections_style_info: None,
            element_templates: None,
            module_bytecode: BTreeMap::new(),
        };
        while !reader.is_empty() {
            let label = reader.read_u32()?;
            let length = reader.read_u32()? as usize;
            let content = reader.read_bytes(length)?;

            match label {
                l if l == SectionLabel::Configurations as u32 => {
                    const SECTION: &str = "Configurations";
                    let text = sections::decode_utf16_text(content, SECTION)?;
                    let config = C::read(&text)
                        .map_err(|source| DecodeError::Json {
                            section: SECTION,
                            source,
                        })?
                        .ok_or_else(|| DecodeError::InvalidSection {
                            section: SECTION,
                            reason: "expected a JSON object".to_owned(),
                        })?;
                    sections.config = Some(config);
                }
                l if l == SectionLabel::LepusCode as u32 => {
                    sections.lepus_code = sections::decode_string_map(content, "LepusCode")?;
                }
                l if l == SectionLabel::Manifest as u32 => {
                    sections.manifest = sections::decode_string_map(content, "Manifest")?;
                }
                l if l == SectionLabel::CustomSections as u32 => {
                    sections.custom_sections =
                        Some(sections::decode_utf16_json(content, "CustomSections")?);
                }
                l if l == SectionLabel::StyleInfo as u32 => {
                    sections.style_info = Some(content);
                }
                l if l == SectionLabel::CustomSectionsStyleInfo as u32 => {
                    sections.custom_sections_style_info = Some(content);
                }
                l if l == SectionLabel::ElementTemplates as u32 => {
                    sections.element_templates = Some(content);
                }
                l if l == SectionLabel::ModuleBytecode as u32 => {
                    sections.module_bytecode = module_bytecode(content, modules)?;
                }
                other => return Err(DecodeError::UnknownSection(other)),
            }
        }
        Ok(sections)
    }
}

impl Sections<'_, PageConfig> {
    pub(crate) fn page_config(&self) -> PageConfig {
        self.config.unwrap_or_else(config::all_off)
    }
}

#[derive(Debug)]
pub(crate) struct Scan<'a> {
    pub(crate) config: PageConfig,
    pub(crate) has_root: bool,
    pub(crate) has_style_info: bool,
    pub(crate) module_bytecode: BTreeMap<&'a str, &'a [u8]>,
}

pub(crate) fn scan(bytes: &[u8], modules: ModuleSections) -> Result<Scan<'_>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let magic0 = reader.read_u32()?;
    let magic1 = reader.read_u32()?;
    if magic0 != MAGIC_0 || magic1 != MAGIC_1 {
        return Err(DecodeError::BadMagic { magic0, magic1 });
    }
    let version = reader.read_u32()?;
    if version > 1 {
        return Err(DecodeError::UnsupportedVersion(version));
    }

    let mut scan = Scan {
        config: config::all_off(),
        has_root: false,
        has_style_info: false,
        module_bytecode: BTreeMap::new(),
    };
    while !reader.is_empty() {
        let label = reader.read_u32()?;
        let length = reader.read_u32()? as usize;
        let content = reader.read_bytes(length)?;
        match label {
            l if l == SectionLabel::Configurations as u32 => {
                const SECTION: &str = "Configurations";
                let text = sections::decode_utf16_text(content, SECTION)?;
                scan.config = PageConfig::read(&text)
                    .map_err(|source| DecodeError::Json {
                        section: SECTION,
                        source,
                    })?
                    .ok_or_else(|| DecodeError::InvalidSection {
                        section: SECTION,
                        reason: "expected a JSON object".to_owned(),
                    })?;
            }
            l if l == SectionLabel::LepusCode as u32 => {
                scan.has_root = sections::string_map_has_key(content, b"root");
            }
            l if l == SectionLabel::StyleInfo as u32 => scan.has_style_info = true,
            l if l == SectionLabel::ModuleBytecode as u32 => {
                scan.module_bytecode = module_bytecode(content, modules)?;
            }
            l if l == SectionLabel::Manifest as u32
                || l == SectionLabel::CustomSections as u32
                || l == SectionLabel::CustomSectionsStyleInfo as u32
                || l == SectionLabel::ElementTemplates as u32 => {}
            other => return Err(DecodeError::UnknownSection(other)),
        }
    }
    Ok(scan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module_section(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut content = u32::try_from(entries.len()).unwrap().to_le_bytes().to_vec();
        for (path, bytes) in entries {
            for field in [path.as_bytes(), bytes] {
                content.extend_from_slice(&u32::try_from(field.len()).unwrap().to_le_bytes());
                content.extend_from_slice(field);
            }
        }
        content
    }

    fn bundle(content: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for word in [MAGIC_0, MAGIC_1, 1, SectionLabel::ModuleBytecode as u32] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.extend_from_slice(&u32::try_from(content.len()).unwrap().to_le_bytes());
        bytes.extend_from_slice(content);
        bytes
    }

    fn accept() -> ModuleSections {
        #[expect(unsafe_code, reason = "a test value")]
        // SAFETY: these tests only read the section; no module is built from its bytes.
        let bundles = unsafe { crate::BytecodeBundles::new() };
        ModuleSections::Accept(bundles)
    }

    #[test]
    fn module_bytecode_entries_round_trip() {
        let entries: [(&str, &[u8]); 2] = [("/root.js", b"\x01\x02"), ("lib/a b.js", b"")];
        let bytes = bundle(&module_section(&entries));
        let sections = Sections::<PageConfig>::decode(&bytes, accept()).unwrap();
        assert_eq!(
            sections.module_bytecode.into_iter().collect::<Vec<_>>(),
            [("/root.js", &b"\x01\x02"[..]), ("lib/a b.js", &b""[..])]
        );
        let scan = scan(&bytes, accept()).unwrap();
        assert_eq!(
            scan.module_bytecode.keys().copied().collect::<Vec<_>>(),
            ["/root.js", "lib/a b.js"]
        );
    }

    #[test]
    fn a_truncated_or_duplicate_module_bytecode_section_is_an_error() {
        let content = module_section(&[("root.js", b"\x01\x02\x03")]);
        for end in 0..content.len() {
            let bytes = bundle(&content[..end]);
            assert!(
                Sections::<PageConfig>::decode(&bytes, accept()).is_err(),
                "{end}"
            );
            assert!(scan(&bytes, accept()).is_err(), "{end}");
        }
        let bytes = bundle(&module_section(&[("root.js", b"a"), ("root.js", b"b")]));
        for error in [
            Sections::<PageConfig>::decode(&bytes, accept()).unwrap_err(),
            scan(&bytes, accept()).unwrap_err(),
        ] {
            assert!(
                matches!(&error, DecodeError::InvalidSection { section: "ModuleBytecode", reason }
                    if reason.contains("`root.js` occurs twice")),
                "{error}"
            );
        }
    }

    #[test]
    fn module_bytecode_is_refused_by_default() {
        let bytes = bundle(&module_section(&[("root.js", b"\x01")]));
        for error in [
            Sections::<PageConfig>::decode(&bytes, ModuleSections::Refuse).unwrap_err(),
            scan(&bytes, ModuleSections::Refuse).unwrap_err(),
            decode(&bytes).unwrap_err(),
        ] {
            assert!(
                matches!(error, DecodeError::ModuleBytecodeRefused),
                "{error}"
            );
        }
    }
}
