//! Разбор метаданных проекта 1C:EDT: `.mdo`, `.form`.
//!
//! Функции отдают те же структуры, что `meta`, `meta2`, `integration` и
//! `forms`, в той же форме значений: индекс не должен зависеть от того, из
//! какой раскладки он собран. Где EDT пишет иначе — приводится здесь.
//!
//! # Чем `.mdo` отличается от XML по содержанию
//!
//! * **Умолчания опускаются.** `Balance` у регистра накопления, `Deny` у
//!   авторегистрации, нулевая длина строки — в выгрузке записаны явно, в EDT
//!   тега нет. Отсутствие тега здесь факт, а не пробел разбора.
//! * **Предопределённые и состав плана обмена** лежат внутри `.mdo`.
//! * **Права, СКД и пакеты XDTO** — тот же формат, что в выгрузке, другое имя
//!   файла; их читают общие разборщики.
//!
//! Файл разбирается в дерево, а не потоком: вид узла в EDT задаёт его место
//! (`attributes` бывает у объекта, у табличной части и у формы), и по дереву
//! это видно без счётчиков глубины.

use crate::dcs::{read_tree, Node};
use crate::forms::{FormElement, СОБЫТИЯ_EXT_INFO};
use crate::integration::{
    parse_package_types, HttpMethod, HttpService, HttpTemplate, RegisterMovement, WebOperation,
    WebService, XdtoPackage,
};
use crate::meta::{strip_suffix, Attribute, MetaObject, PredefinedItem, CATEGORIES};
use crate::meta2::{
    split_handler, CommonModuleFlags, EventSubscription, ExchangeContentItem, FunctionalOption,
    ScheduledJob,
};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------- обход

/// Объекты категории: `<Категория>/<Имя>/<Имя>.mdo`.
pub fn category_files(src: &Path, category: &str) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(src.join(category)) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let mdo = e.path().join(format!("{name}.mdo"));
            mdo.is_file().then_some((name, mdo))
        })
        .collect()
}

/// Все объекты метаданных проекта, с вложенными подсистемами.
pub fn collect_objects(src: &Path) -> Vec<(String, PathBuf)> {
    fn собрать(dir: &Path, cat: &str, out: &mut Vec<(String, PathBuf)>) {
        for (_, mdo) in category_files(dir, cat) {
            let объект = mdo.parent().map(Path::to_path_buf);
            out.push((cat.to_string(), mdo));
            if let (Some(d), "Subsystems") = (объект, cat) {
                собрать(&d, cat, out);
            }
        }
    }
    let mut out = Vec::new();
    for cat in CATEGORIES {
        собрать(src, cat, &mut out);
    }
    out
}

// ---------------------------------------------------------------- общее

fn opt(n: &Node, tag: &str) -> Option<String> {
    n.child(tag)
        .map(|c| c.text.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn flag(n: &Node, tag: &str) -> bool {
    opt(n, tag).as_deref() == Some("true")
}

fn texts(n: &Node, tag: &str) -> Vec<String> {
    n.all(tag)
        .map(|c| c.text.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Синоним: по узлу `<synonym>` на язык. Русский, без него — первый.
fn synonym(n: &Node) -> Option<String> {
    n.all("synonym")
        .find(|s| s.text_of("key") == "ru")
        .or_else(|| n.child("synonym"))
        .and_then(|s| opt(s, "value"))
}

fn adopted(n: &Node) -> bool {
    opt(n, "objectBelonging").as_deref() == Some("Adopted")
}

/// Имя типа в форме индекса. EDT зовёт дату со временем `Date`, а вид даты
/// держит в квалификаторе; выгрузка пишет `xs:dateTime` всегда.
///
/// Соответствие снято сверкой двух индексов одной конфигурации (28.12.2026):
/// проект EDT против XML, выгруженной из него самой EDT.
fn type_name(t: &str) -> String {
    match t {
        "Date" => "DateTime",
        "AnyRef" => "AnyIBRef",
        "ValueList" => "ValueListType",
        "DataCompositionSettingsComposer" => "SettingsComposer",
        other => other,
    }
    .to_string()
}

/// Тип реквизита формы: в `form_elements` он хранится с префиксом
/// пространства имён, как записан в `Form.xml`. Тип, префикс которого не
/// сверен, остаётся без него — выдуманный префикс хуже отсутствующего.
fn form_type(t: &str) -> String {
    let префикс = match t {
        "String" => return "xs:string".to_string(),
        "Boolean" => return "xs:boolean".to_string(),
        "Number" => return "xs:decimal".to_string(),
        "DateTime" => return "xs:dateTime".to_string(),
        "ValueTable"
        | "ValueTree"
        | "ValueListType"
        | "UUID"
        | "StandardPeriod"
        | "StandardBeginningDate"
        | "TypeDescription" => "v8",
        "FormattedString" | "Color" | "Font" | "Picture" | "VerticalAlign" => "v8ui",
        "SpreadsheetDocument" => "mxl",
        "FormattedDocument" => "fd",
        "SettingsComposer" => "dcsset",
        "Planner" => "pl",
        "DynamicList" | "ConstantsSet" | "ReportObject" => "cfg",
        // `CatalogRef.X`, `DefinedType.X` и ссылки на вид целиком: `CatalogRef`.
        t if t.contains('.') || t.ends_with("Ref") => "cfg",
        t => return t.to_string(),
    };
    format!("{префикс}:{t}")
}

/// Типы из `<type>` / `<valueType>` / `<commandParameterType>`.
fn types(n: &Node, tag: &str) -> Vec<String> {
    n.child(tag)
        .map(|t| texts(t, "types").iter().map(|s| type_name(s)).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- объект

fn attribute(n: &Node, kind: &'static str, ts_name: Option<&str>) -> Option<Attribute> {
    let mut a = Attribute {
        name: opt(n, "name")?,
        synonym: synonym(n),
        types: types(n, "type"),
        kind,
        ts_name: ts_name.map(str::to_string),
        adopted: adopted(n),
        ..Attribute::default()
    };
    if let Some(t) = n.child("type") {
        // Квалификатор есть, а числа в нём нет — значит ноль: EDT опускает
        // умолчания. Нет самого квалификатора — типа такого вида нет.
        let число =
            |q: &Node, tag: &str| Some(opt(q, tag).and_then(|v| v.parse().ok()).unwrap_or(0));
        if let Some(q) = t.child("stringQualifiers") {
            a.length = число(q, "length");
        }
        if let Some(q) = t.child("numberQualifiers") {
            a.precision = число(q, "precision");
            a.scale = число(q, "scale");
        }
        if let Some(q) = t.child("dateQualifiers") {
            a.date_fractions =
                Some(opt(q, "dateFractions").unwrap_or_else(|| "DateTime".to_string()));
        }
    }
    Some(a)
}

fn predefined(items: &Node, out: &mut Vec<PredefinedItem>) {
    for n in &items.children {
        // Верхний уровень — `items`, вложенные в группу — `content`,
        // подчинённые счёту или виду расчёта — `childItems`.
        if !matches!(n.name.as_str(), "items" | "content" | "childItems") {
            continue;
        }
        if let Some(name) = opt(n, "name") {
            out.push(PredefinedItem {
                name,
                // Код бывает и простым текстом, и значением с типом.
                code: n
                    .child("code")
                    .and_then(|c| opt(c, "value").or_else(|| opt(n, "code"))),
                description: opt(n, "description"),
                is_folder: flag(n, "isFolder"),
                types: types(n, "type"),
            });
        }
        predefined(n, out);
    }
}

/// Объект метаданных и его предопределённые элементы.
pub fn parse_object(
    path: &Path,
    category: &str,
    rel: &str,
) -> Option<(MetaObject, Vec<PredefinedItem>)> {
    let root = read_tree(path)?;
    let mut o = MetaObject {
        name: opt(&root, "name")?,
        category: category.to_string(),
        synonym: synonym(&root),
        source_file: rel.to_string(),
        adopted: adopted(&root),
        type_refs: types(&root, "type")
            .iter()
            .map(|t| strip_suffix(t))
            .collect(),
        based_on: texts(&root, "basedOn"),
        owners: texts(&root, "owners"),
        command_parameter_type: types(&root, "commandParameterType"),
        default_object_form: opt(&root, "defaultObjectForm"),
        default_list_form: opt(&root, "defaultListForm"),
        ..MetaObject::default()
    };
    if category == "Subsystems" {
        o.content = texts(&root, "content");
    }
    if category == "AccumulationRegisters" {
        o.register_type = Some(opt(&root, "registerType").unwrap_or_else(|| "Balance".to_string()));
    }
    for n in &root.children {
        match n.name.as_str() {
            "attributes"
            | "addressingAttributes"
            | "accountingFlags"
            | "extDimensionAccountingFlags" => o.attributes.extend(attribute(n, "attribute", None)),
            "dimensions" => o.attributes.extend(attribute(n, "dimension", None)),
            "resources" => o.attributes.extend(attribute(n, "resource", None)),
            "tabularSections" => {
                let тч = opt(n, "name").unwrap_or_default();
                o.attributes.extend(
                    n.all("attributes")
                        .filter_map(|a| attribute(a, "ts_attribute", Some(&тч))),
                );
            }
            "enumValues" if !adopted(n) => o.enum_values.extend(opt(n, "name")),
            _ => {}
        }
    }
    let mut pre = Vec::new();
    if let Some(p) = root.child("predefined") {
        predefined(p, &mut pre);
    }
    Some((o, pre))
}

/// Языки конфигурации: отдельных файлов у них в EDT нет, они в манифесте.
pub fn parse_languages(manifest: &Path, rel: &str) -> Vec<MetaObject> {
    let Some(root) = read_tree(manifest) else {
        return Vec::new();
    };
    root.all("languages")
        .filter_map(|n| {
            Some(MetaObject {
                name: opt(n, "name")?,
                category: "Languages".to_string(),
                synonym: synonym(n),
                source_file: rel.to_string(),
                adopted: adopted(n),
                ..MetaObject::default()
            })
        })
        .collect()
}

// ---------------------------------------------------------------- meta2

pub fn parse_event_subscription(path: &Path, rel: &str) -> Option<EventSubscription> {
    let n = read_tree(path)?;
    let (hm, hp) = split_handler(&n.text_of("handler"));
    Some(EventSubscription {
        name: opt(&n, "name")?,
        synonym: synonym(&n),
        event: opt(&n, "event"),
        handler_module: hm,
        handler_procedure: hp,
        source_types: types(&n, "source"),
        file: rel.to_string(),
    })
}

pub fn parse_scheduled_job(path: &Path, rel: &str) -> Option<ScheduledJob> {
    let n = read_tree(path)?;
    let method = opt(&n, "methodName");
    let (hm, hp) = method.as_deref().map(split_handler).unwrap_or_default();
    let число = |tag| opt(&n, tag).and_then(|v| v.parse().ok()).unwrap_or(0);
    Some(ScheduledJob {
        name: opt(&n, "name")?,
        synonym: synonym(&n),
        method_name: method,
        handler_module: hm,
        handler_procedure: hp,
        use_: flag(&n, "use"),
        predefined: flag(&n, "predefined"),
        restart_count: число("restartCountOnFailure"),
        restart_interval: число("restartIntervalOnFailure"),
        file: rel.to_string(),
    })
}

pub fn parse_functional_option(path: &Path, rel: &str) -> Option<FunctionalOption> {
    let n = read_tree(path)?;
    Some(FunctionalOption {
        name: opt(&n, "name")?,
        synonym: synonym(&n),
        location: opt(&n, "location"),
        content: texts(&n, "content"),
        file: rel.to_string(),
    })
}

pub fn parse_common_module(path: &Path, rel: &str) -> Option<CommonModuleFlags> {
    let n = read_tree(path)?;
    Some(CommonModuleFlags {
        name: opt(&n, "name")?,
        global: flag(&n, "global"),
        client_managed: flag(&n, "clientManagedApplication"),
        client_ordinary: flag(&n, "clientOrdinaryApplication"),
        server: flag(&n, "server"),
        server_call: flag(&n, "serverCall"),
        external_connection: flag(&n, "externalConnection"),
        privileged: flag(&n, "privileged"),
        file: rel.to_string(),
    })
}

/// Состав плана обмена — `<content>` прямо в его `.mdo`.
pub fn parse_exchange_content(path: &Path, plan: &str, rel: &str) -> Vec<ExchangeContentItem> {
    let Some(root) = read_tree(path) else {
        return Vec::new();
    };
    root.all("content")
        .filter_map(|n| {
            Some(ExchangeContentItem {
                plan_name: plan.to_string(),
                object_ref: opt(n, "mdObject")?,
                auto_record: i64::from(n.text_of("autoRecord") == "Allow"),
                path: rel.to_string(),
            })
        })
        .collect()
}

// ---------------------------------------------------------------- интеграция

pub fn parse_declared_movements(path: &Path, document: &str, rel: &str) -> Vec<RegisterMovement> {
    let Some(root) = read_tree(path) else {
        return Vec::new();
    };
    texts(&root, "registerRecords")
        .iter()
        .map(|r| RegisterMovement {
            document_name: document.to_string(),
            register_name: r.rsplit('.').next().unwrap_or(r).to_string(),
            source: "declared",
            file: rel.to_string(),
        })
        .collect()
}

/// Пакет XDTO. Схема — `Package.xdto` рядом, формат тот же, что `Package.bin`.
pub fn parse_xdto_package(path: &Path, rel: &str) -> Option<XdtoPackage> {
    let n = read_tree(path)?;
    let types = std::fs::read(path.with_file_name("Package.xdto"))
        .map(|b| {
            let b = b.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&b);
            parse_package_types(&String::from_utf8_lossy(b))
        })
        .unwrap_or_default();
    Some(XdtoPackage {
        name: opt(&n, "name")?,
        namespace: n.text_of("namespace"),
        types,
        file: rel.to_string(),
    })
}

/// Тип XDTO: в EDT имя и пространство имён раздельно, в индексе — одним
/// именем с префиксом у типов XML Schema и ядра платформы. Прочие префиксы
/// выгрузка выдумывает на месте (`d5p1:`), и повторять их нечего.
fn xdto_type(n: &Node, tag: &str) -> Option<String> {
    let t = n.child(tag)?;
    let name = opt(t, "name")?;
    Some(match t.text_of("nsUri").as_str() {
        "http://www.w3.org/2001/XMLSchema" => format!("xs:{name}"),
        "http://v8.1c.ru/8.1/data/core" => format!("v8:{name}"),
        _ => name,
    })
}

pub fn parse_web_service(path: &Path, rel: &str) -> Option<WebService> {
    let root = read_tree(path)?;
    Some(WebService {
        name: opt(&root, "name")?,
        namespace: root.text_of("namespace"),
        operations: root
            .all("operations")
            .filter_map(|o| {
                Some(WebOperation {
                    name: opt(o, "name")?,
                    return_type: xdto_type(o, "xdtoReturningValueType"),
                    procedure_name: opt(o, "procedureName"),
                    params: o.all("parameters").filter_map(|p| opt(p, "name")).collect(),
                })
            })
            .collect(),
        file: rel.to_string(),
    })
}

pub fn parse_http_service(path: &Path, rel: &str) -> Option<HttpService> {
    let root = read_tree(path)?;
    Some(HttpService {
        name: opt(&root, "name")?,
        root_url: root.text_of("rootURL"),
        templates: root
            .all("urlTemplates")
            .filter_map(|t| {
                Some(HttpTemplate {
                    name: opt(t, "name")?,
                    template: opt(t, "template"),
                    methods: t
                        .all("methods")
                        .map(|m| HttpMethod {
                            name: m.text_of("name"),
                            // `GET` — умолчание, EDT его не пишет.
                            http_method: opt(m, "httpMethod").or(Some("GET".to_string())),
                            handler: opt(m, "handler"),
                        })
                        .collect(),
                })
            })
            .collect(),
        file: rel.to_string(),
    })
}

// ---------------------------------------------------------------- формы

/// Вид элемента именем тега выгрузки: `FormField` + `InputField` → `InputField`.
fn вид_элемента(n: &Node) -> String {
    let вид = opt(n, "type");
    match n.typ.as_str() {
        "FormField" if вид.as_deref() == Some("SpreadsheetDocumentField") => {
            "SpreadSheetDocumentField".to_string()
        }
        "FormField" | "FormGroup" | "Addition" => вид.unwrap_or_default(),
        // Умолчание — картинка: у надписи `<type>Label` записан всегда.
        "Decoration" => format!("{}Decoration", вид.as_deref().unwrap_or("Picture")),
        // `Button`, `Table`: `<type>` кнопки — её оформление, а не вид элемента.
        other => other.to_string(),
    }
}

fn путь_данных(n: &Node) -> String {
    n.child("dataPath")
        .map(|d| texts(d, "segments").join("."))
        .unwrap_or_default()
}

/// Обработчики узла: свои и из `<extInfo>`.
fn обработчики(n: &Node) -> impl Iterator<Item = (String, String)> + '_ {
    n.all("handlers")
        .chain(n.all("extInfo").flat_map(|x| x.all("handlers")))
        .filter_map(|h| Some((opt(h, "event")?, opt(h, "name")?)))
}

/// Разобрать `Form.form`.
pub fn parse_form(
    path: &Path,
    object_name: &str,
    category: &str,
    form_name: &str,
    rel: &str,
) -> Vec<FormElement> {
    let Some(root) = read_tree(path) else {
        return Vec::new();
    };
    let образец = FormElement {
        object_name: object_name.to_string(),
        category: category.to_string(),
        form_name: form_name.to_string(),
        file: rel.to_string(),
        ..FormElement::default()
    };
    let mut out = Vec::new();
    for (event, handler) in обработчики(&root) {
        let scope = if СОБЫТИЯ_EXT_INFO.contains(&event.as_str()) {
            "ext_info"
        } else {
            "form"
        };
        out.push(FormElement {
            kind: "handler",
            scope: scope.to_string(),
            event,
            handler,
            ..образец.clone()
        });
    }
    элементы(&root, &образец, &mut out);
    for a in root.all("attributes") {
        if let Some(name) = opt(a, "name") {
            out.push(FormElement {
                kind: "attribute",
                element_name: name,
                element_type: types(a, "valueType")
                    .iter()
                    .map(|t| form_type(t))
                    .collect::<Vec<_>>()
                    .join(", "),
                attribute_is_main: flag(a, "main"),
                ..образец.clone()
            });
        }
    }
    for c in root.all("formCommands") {
        if let Some(name) = opt(c, "name") {
            out.push(FormElement {
                kind: "command",
                element_name: name,
                handler: c
                    .child("action")
                    .and_then(|a| a.child("handler"))
                    .map(|h| h.text_of("name"))
                    .unwrap_or_default(),
                ..образец.clone()
            });
        }
    }
    out
}

/// Обработчики элементов — обходом всего дерева: элементы вложены и в
/// группы, и в командные панели, и в контекстные меню.
fn элементы(n: &Node, образец: &FormElement, out: &mut Vec<FormElement>) {
    for c in &n.children {
        let служебный = matches!(
            c.name.as_str(),
            "autoCommandBar" | "contextMenu" | "extendedTooltip"
        );
        if c.name == "items" || служебный {
            for (event, handler) in обработчики(c) {
                let mut h = FormElement {
                    kind: "handler",
                    scope: "ext_info".to_string(),
                    event,
                    handler,
                    ..образец.clone()
                };
                if !служебный {
                    h.scope = "element".to_string();
                    h.element_name = c.text_of("name");
                    h.element_type = вид_элемента(c);
                    h.data_path = путь_данных(c);
                }
                out.push(h);
            }
        }
        элементы(c, образец, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn файл(имя: &str, xml: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("gyrfalcon-meta-edt-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(имя);
        std::fs::write(&p, xml).unwrap();
        p
    }

    #[test]
    fn справочник_с_тч_и_предопределёнными() {
        let p = файл(
            "Товары.mdo",
            r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1">
  <name>Товары</name>
  <synonym><key>en</key><value>Goods</value></synonym>
  <synonym><key>ru</key><value>Товары и услуги</value></synonym>
  <defaultObjectForm>Catalog.Товары.Form.ФормаЭлемента</defaultObjectForm>
  <owners>Catalog.Склады</owners>
  <attributes uuid="2">
    <name>Дата</name>
    <type><types>Date</types><dateQualifiers/></type>
  </attributes>
  <attributes uuid="3">
    <name>Вес</name>
    <type><types>Number</types><numberQualifiers><precision>10</precision></numberQualifiers></type>
  </attributes>
  <tabularSections uuid="4">
    <name>Цены</name>
    <synonym><key>ru</key><value>Цены товара</value></synonym>
    <attributes uuid="5">
      <name>Валюта</name>
      <type><types>CatalogRef.Валюты</types></type>
    </attributes>
  </tabularSections>
  <predefined>
    <items id="6">
      <name>Услуги</name><description>Группа услуг</description>
      <code xsi:type="core:StringValue"><value>001</value></code>
      <isFolder>true</isFolder>
      <content id="7"><name>Доставка</name><description>Доставка</description></content>
    </items>
  </predefined>
</mdclass:Catalog>"#,
        );
        let (o, pre) = parse_object(&p, "Catalogs", "Catalogs/Товары/Товары.mdo").unwrap();
        assert_eq!(o.name, "Товары");
        assert_eq!(o.synonym.as_deref(), Some("Товары и услуги"));
        assert_eq!(o.owners, ["Catalog.Склады"]);
        let реквизиты: Vec<_> = o
            .attributes
            .iter()
            .map(|a| (a.name.as_str(), a.kind))
            .collect();
        assert_eq!(
            реквизиты,
            [
                ("Дата", "attribute"),
                ("Вес", "attribute"),
                ("Валюта", "ts_attribute")
            ]
        );
        assert_eq!(o.attributes[0].types, ["DateTime"]);
        assert_eq!(o.attributes[0].date_fractions.as_deref(), Some("DateTime"));
        // Дробной части в файле нет — это ноль, а не «не разобрали».
        assert_eq!(
            (o.attributes[1].precision, o.attributes[1].scale),
            (Some(10), Some(0))
        );
        assert_eq!(o.attributes[2].ts_name.as_deref(), Some("Цены"));

        // Вложенный в группу элемент не теряется.
        let и: Vec<_> = pre.iter().map(|p| (p.name.as_str(), p.is_folder)).collect();
        assert_eq!(и, [("Услуги", true), ("Доставка", false)]);
        assert_eq!(pre[0].code.as_deref(), Some("001"));
    }

    #[test]
    fn вид_регистра_накопления_по_умолчанию_остатки() {
        let регистр = |вид: &str| {
            let p = файл(
                "Рег.mdo",
                &format!("<x:AccumulationRegister><name>Р</name>{вид}</x:AccumulationRegister>"),
            );
            parse_object(&p, "AccumulationRegisters", "x")
                .unwrap()
                .0
                .register_type
        };
        assert_eq!(регистр("").as_deref(), Some("Balance"));
        assert_eq!(
            регистр("<registerType>Turnovers</registerType>").as_deref(),
            Some("Turnovers")
        );
    }

    #[test]
    fn испорченный_mdo_даёт_отказ() {
        let p = файл("Битый.mdo", "<x:Catalog><name>А</name><a <b></x:Catalog>");
        assert!(parse_object(&p, "Catalogs", "x").is_none());
    }

    #[test]
    fn состав_плана_обмена_из_mdo() {
        let p = файл(
            "План.mdo",
            "<x:ExchangePlan><name>План</name>\
             <content><mdObject>Catalog.А</mdObject><autoRecord>Allow</autoRecord></content>\
             <content><mdObject>Catalog.Б</mdObject></content></x:ExchangePlan>",
        );
        let c: Vec<_> = parse_exchange_content(&p, "План", "x")
            .into_iter()
            .map(|c| (c.object_ref, c.auto_record))
            .collect();
        assert_eq!(
            c,
            [("Catalog.А".to_string(), 1), ("Catalog.Б".to_string(), 0)]
        );
    }

    #[test]
    fn оборванный_файл_не_даёт_объекта() {
        let p = файл(
            "Обрыв.mdo",
            "<m:Catalog><name>Товар</name><attributes><name>Артикул</name></attributes>",
        );
        assert!(parse_object(&p, "Catalogs", "x").is_none());
    }

    #[test]
    fn форма_даёт_те_же_виды_что_выгрузка() {
        let p = файл(
            "Form.form",
            r#"<form:Form xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <items xsi:type="form:FormGroup">
    <name>Группа</name><type>UsualGroup</type>
    <items xsi:type="form:FormField">
      <name>Табло</name><type>SpreadsheetDocumentField</type>
      <dataPath xsi:type="form:DataPath"><segments>Объект.Табло</segments></dataPath>
      <extInfo xsi:type="form:SpreadSheetDocFieldExtInfo">
        <handlers><event>Selection</event><name>ТаблоВыбор</name></handlers>
      </extInfo>
    </items>
  </items>
  <handlers><event>OnOpen</event><name>ПриОткрытии</name></handlers>
  <attributes>
    <name>Объект</name>
    <valueType><types>DocumentObject.Заказ</types></valueType>
    <main>true</main>
  </attributes>
  <attributes>
    <name>Список</name>
    <valueType><types>ValueList</types></valueType>
    <columns><name>К</name><valueType><types>String</types></valueType></columns>
  </attributes>
  <formCommands>
    <name>Печать</name>
    <action xsi:type="form:FormCommandHandlerContainer"><handler><name>ПечатьВыполнить</name></handler></action>
  </formCommands>
  <extInfo xsi:type="form:DocumentFormExtInfo">
    <handlers><event>AfterWrite</event><name>ПослеЗаписи</name></handlers>
  </extInfo>
</form:Form>"#,
        );
        let э = parse_form(&p, "Заказ", "Documents", "Ф", "x");
        let обработчики: Vec<_> = э
            .iter()
            .filter(|e| e.kind == "handler")
            .map(|e| {
                (
                    e.scope.as_str(),
                    e.element_name.as_str(),
                    e.handler.as_str(),
                )
            })
            .collect();
        assert_eq!(
            обработчики,
            [
                ("form", "", "ПриОткрытии"),
                ("ext_info", "", "ПослеЗаписи"),
                ("element", "Табло", "ТаблоВыбор"),
            ]
        );
        let табло = э.iter().find(|e| e.element_name == "Табло").unwrap();
        assert_eq!(табло.element_type, "SpreadSheetDocumentField");
        assert_eq!(табло.data_path, "Объект.Табло");
        let типы: Vec<_> = э
            .iter()
            .filter(|e| e.kind == "attribute")
            .map(|e| (e.element_type.as_str(), e.attribute_is_main))
            .collect();
        assert_eq!(
            типы,
            [
                ("cfg:DocumentObject.Заказ", true),
                ("v8:ValueListType", false)
            ]
        );
        assert!(э
            .iter()
            .any(|e| e.kind == "command" && e.handler == "ПечатьВыполнить"));
    }
}
