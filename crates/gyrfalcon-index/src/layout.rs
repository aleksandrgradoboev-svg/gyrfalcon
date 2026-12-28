//! Раскладка исходников: XML-выгрузка Конфигуратора или проект 1C:EDT.
//!
//! # Чем раскладки отличаются
//!
//! | Что | Выгрузка | EDT |
//! |---|---|---|
//! | манифест | `Configuration.xml` | `Configuration/Configuration.mdo` |
//! | объект | `Catalogs/X.xml` | `Catalogs/X/X.mdo` |
//! | модуль | `Catalogs/X/Ext/ObjectModule.bsl` | `Catalogs/X/ObjectModule.bsl` |
//! | модуль формы | `…/Forms/Ф/Ext/Form/Module.bsl` | `…/Forms/Ф/Module.bsl` |
//! | форма | `…/Forms/Ф/Ext/Form.xml` | `…/Forms/Ф/Form.form` |
//! | права | `Roles/Р/Ext/Rights.xml` | `Roles/Р/Rights.rights` |
//! | СКД | `…/Templates/М/Ext/Template.xml` | `…/Templates/М/Template.dcs` |
//! | справка | `…/Ext/Help/ru.html` | `…/Help/ru.html` |
//!
//! Предопределённые элементы и состав плана обмена в EDT лежат внутри `.mdo`,
//! а не отдельными файлами. Формат определяется **на каждый корень**, а не на
//! проект: расширение может лежать в другой раскладке, чем конфигурация.

use std::path::{Path, PathBuf};

/// Раскладка дерева исходников.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFormat {
    /// XML-выгрузка Конфигуратора.
    Xml,
    /// Проект 1C:EDT.
    Edt,
}

/// Манифест EDT относительно каталога `src` проекта.
const МАНИФЕСТ_EDT: &str = "Configuration/Configuration.mdo";

/// Найти корень исходников и его раскладку.
///
/// Для EDT принимается и каталог `src`, и корень проекта над ним. `None` —
/// манифеста нет ни в одной раскладке: каталог не является конфигурацией.
pub fn detect(path: &Path) -> Option<(PathBuf, SourceFormat)> {
    if path.join("Configuration.xml").is_file() {
        return Some((path.to_path_buf(), SourceFormat::Xml));
    }
    [path.to_path_buf(), path.join("src")]
        .into_iter()
        .find(|p| p.join(МАНИФЕСТ_EDT).is_file())
        .map(|p| (p, SourceFormat::Edt))
}

/// Манифест конфигурации в найденном корне.
pub fn manifest(root: &Path, format: SourceFormat) -> PathBuf {
    match format {
        SourceFormat::Xml => root.join("Configuration.xml"),
        SourceFormat::Edt => root.join(МАНИФЕСТ_EDT),
    }
}

/// Файл описывает метаданные: его правка требует полной пересборки индекса.
///
/// Один список на сборку, сторож свежести и автодосборку: разойдись они —
/// правка `.mdo` прошла бы незамеченной, и индекс остался бы «свежим».
pub fn is_metadata(path: &Path) -> bool {
    расширение_из(path, &["xml", "mdo", "form", "rights", "dcs", "xdto"])
}

/// Файл читается сборкой индекса: модуль или метаданные.
pub fn is_indexed(path: &Path) -> bool {
    расширение_из(path, &["bsl"]) || is_metadata(path)
}

fn расширение_из(path: &Path, список: &[&str]) -> bool {
    path.extension()
        .and_then(|x| x.to_str())
        .is_some_and(|x| список.iter().any(|r| x.eq_ignore_ascii_case(r)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn каталог(метка: &str, файл: Option<&str>) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gyrfalcon-layout-{метка}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        if let Some(f) = файл {
            let p = d.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "<x/>").unwrap();
        }
        d
    }

    #[test]
    fn раскладка_определяется_по_манифесту() {
        let src = каталог("src", Some("Configuration/Configuration.mdo"));
        assert_eq!(detect(&src), Some((src.clone(), SourceFormat::Edt)));

        let проект = каталог("proj", Some("src/Configuration/Configuration.mdo"));
        assert_eq!(
            detect(&проект),
            Some((проект.join("src"), SourceFormat::Edt))
        );

        let xml = каталог("xml", Some("Configuration.xml"));
        assert_eq!(detect(&xml), Some((xml.clone(), SourceFormat::Xml)));

        assert_eq!(detect(&каталог("пусто", None)), None);
    }

    #[test]
    fn правка_edt_считается_правкой_метаданных() {
        for f in [
            "А.mdo",
            "Form.form",
            "Rights.rights",
            "Template.dcs",
            "Б.XML",
        ] {
            assert!(is_metadata(Path::new(f)), "{f}");
        }
        assert!(!is_metadata(Path::new("Module.bsl")));
        assert!(is_indexed(Path::new("Module.bsl")));
        assert!(!is_indexed(Path::new("readme.md")));
    }
}
