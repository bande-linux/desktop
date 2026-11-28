use crate::client::{Component, Service};
use crate::http::{Error, join, same_resource};

pub const DAV: &str = "DAV:";
pub const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
pub const CARDDAV: &str = "urn:ietf:params:xml:ns:carddav";
pub const CALSERVER: &str = "http://calendarserver.org/ns/";
pub const CALENDAR_COLOR_NS: &str = "http://apple.com/ns/ical/";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Element {
    pub namespace: String,
    pub name: String,
    pub text: String,
    pub attributes: Vec<(String, String)>,
    pub children: Vec<Element>,
}

impl Element {
    fn from_node(node: roxmltree::Node) -> Self {
        let children: Vec<Self> = node
            .children()
            .filter(|child| child.is_element())
            .map(Self::from_node)
            .collect();
        let text = match children.is_empty() {
            true => node.text().unwrap_or_default().trim().to_owned(),
            false => String::new(),
        };
        Self {
            namespace: node.tag_name().namespace().unwrap_or_default().to_owned(),
            name: node.tag_name().name().to_owned(),
            text,
            attributes: node
                .attributes()
                .map(|attribute| (attribute.name().to_owned(), attribute.value().to_owned()))
                .collect(),
            children,
        }
    }

    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn is(&self, namespace: &str, name: &str) -> bool {
        self.namespace == namespace && self.name == name
    }

    pub fn child(&self, namespace: &str, name: &str) -> Option<&Self> {
        self.children.iter().find(|child| child.is(namespace, name))
    }

    pub fn find(&self, namespace: &str, name: &str) -> Option<&Self> {
        self.children
            .iter()
            .find_map(|child| match child.is(namespace, name) {
                true => Some(child),
                false => child.find(namespace, name),
            })
    }

    pub fn hrefs(&self) -> Vec<String> {
        let mut found = Vec::new();
        self.collect_hrefs(&mut found);
        found
    }

    fn collect_hrefs(&self, found: &mut Vec<String>) {
        for child in &self.children {
            match child.is(DAV, "href") {
                true => found.push(child.text.clone()),
                false => child.collect_hrefs(found),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Entry {
    pub href: String,
    pub status: Option<u16>,
    pub props: Vec<Element>,
}

impl Entry {
    pub fn prop(&self, namespace: &str, name: &str) -> Option<&Element> {
        self.props.iter().find(|prop| prop.is(namespace, name))
    }

    /// Whether `current-user-privilege-set` (RFC 3744) says the user may not write here.
    pub fn read_only(&self) -> bool {
        self.prop(DAV, "current-user-privilege-set")
            .is_some_and(|set| {
                set.find(DAV, "write").is_none()
                    && set.find(DAV, "write-content").is_none()
                    && set.find(DAV, "all").is_none()
            })
    }

    /// Whether someone else can read this collection at `url`, as far as the server says: it has
    /// another `owner` (RFC 3744), or the server names whom it is shared with.
    pub fn shared(&self, url: &str) -> bool {
        let principal = |name| {
            let hrefs = self.prop(DAV, name)?.hrefs();
            hrefs.first().map(|href| join(url, href))
        };
        let owned_elsewhere = match (principal("owner"), principal("current-user-principal")) {
            (Some(owner), Some(user)) => !same_resource(&owner, &user),
            _ => false,
        };
        let with_access = |access: &Element| {
            ["shared-owner", "read", "read-write"]
                .iter()
                .any(|kind| access.child(DAV, kind).is_some())
        };
        owned_elsewhere
            || self.prop(DAV, "share-access").is_some_and(with_access)
            || self
                .prop(DAV, "invite")
                .is_some_and(|invite| invite.child(DAV, "sharee").is_some())
            || self
                .prop(CALSERVER, "invite")
                .is_some_and(|invite| invite.child(CALSERVER, "user").is_some())
            || self.prop(DAV, "resourcetype").is_some_and(|kind| {
                ["shared", "shared-owner"]
                    .iter()
                    .any(|shared| kind.child(CALSERVER, shared).is_some())
            })
    }

    pub fn text(&self, namespace: &str, name: &str) -> Option<&str> {
        self.prop(namespace, name)
            .map(|prop| prop.text.as_str())
            .filter(|text| !text.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Multistatus {
    pub entries: Vec<Entry>,
    pub sync_token: Option<String>,
}

fn status_code(text: &str) -> Option<u16> {
    text.split_whitespace().nth(1)?.parse().ok()
}

pub fn parse_element(body: &str) -> Result<Element, Error> {
    let document =
        roxmltree::Document::parse(body).map_err(|error| Error::Xml(error.to_string()))?;
    Ok(Element::from_node(document.root_element()))
}

pub fn parse_multistatus(body: &str) -> Result<Multistatus, Error> {
    let root = parse_element(body)?;
    if !root.is(DAV, "multistatus") {
        return Err(Error::Xml(format!(
            "expected a multistatus, got {}",
            root.name
        )));
    }
    let mut status = Multistatus {
        sync_token: root
            .child(DAV, "sync-token")
            .map(|token| token.text.clone()),
        ..Multistatus::default()
    };
    for response in root
        .children
        .iter()
        .filter(|child| child.is(DAV, "response"))
    {
        let Some(href) = response.child(DAV, "href") else {
            continue;
        };
        let mut entry = Entry {
            href: href.text.clone(),
            status: response
                .child(DAV, "status")
                .and_then(|status| status_code(&status.text)),
            props: Vec::new(),
        };
        for propstat in response
            .children
            .iter()
            .filter(|child| child.is(DAV, "propstat"))
        {
            let fine = propstat
                .child(DAV, "status")
                .and_then(|status| status_code(&status.text))
                .is_none_or(|code| (200..300).contains(&code));
            if let (true, Some(prop)) = (fine, propstat.child(DAV, "prop")) {
                entry.props.extend(prop.children.iter().cloned());
            }
        }
        status.entries.push(entry);
    }
    Ok(status)
}

pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const NAMESPACES: &str = "xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\" xmlns:card=\"urn:ietf:params:xml:ns:carddav\" xmlns:cs=\"http://calendarserver.org/ns/\" xmlns:ic=\"http://apple.com/ns/ical/\"";

pub(crate) const SHARING: [&str; 6] = [
    "d:resourcetype",
    "d:owner",
    "d:current-user-principal",
    "d:share-access",
    "d:invite",
    "cs:invite",
];

pub fn propfind(props: &[&str]) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:propfind {NAMESPACES}><d:prop>{}</d:prop></d:propfind>",
        props
            .iter()
            .map(|prop| format!("<{prop}/>"))
            .collect::<String>()
    )
}

pub fn sync_collection(token: Option<&str>) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:sync-collection {NAMESPACES}><d:sync-token>{}</d:sync-token><d:sync-level>1</d:sync-level><d:prop><d:getetag/></d:prop></d:sync-collection>",
        escape(token.unwrap_or_default())
    )
}

pub fn multiget(service: Service, hrefs: &[String]) -> String {
    let (report, data) = match service {
        Service::CalDav => ("c:calendar-multiget", "c:calendar-data"),
        Service::CardDav => ("card:addressbook-multiget", "card:address-data"),
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<{report} {NAMESPACES}><d:prop><d:getetag/><{data}/></d:prop>{}</{report}>",
        hrefs
            .iter()
            .map(|href| format!("<d:href>{}</d:href>", escape(href)))
            .collect::<String>()
    )
}

pub fn calendar_query(component: Component) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<c:calendar-query {NAMESPACES}><d:prop><d:getetag/></d:prop><c:filter><c:comp-filter name=\"VCALENDAR\"><c:comp-filter name=\"{}\"/></c:comp-filter></c:filter></c:calendar-query>",
        component.name()
    )
}

pub fn set_property(element: &str, value: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:propertyupdate {NAMESPACES}><d:set><d:prop><{element}>{}</{element}></d:prop></d:set></d:propertyupdate>",
        escape(value)
    )
}

pub fn mkcalendar(name: &str, color: &str, component: Component) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<c:mkcalendar {NAMESPACES}><d:set><d:prop><d:displayname>{}</d:displayname><ic:calendar-color>{}</ic:calendar-color><c:supported-calendar-component-set><c:comp name=\"{}\"/></c:supported-calendar-component-set></d:prop></d:set></c:mkcalendar>",
        escape(name),
        escape(color),
        component.name()
    )
}

#[cfg(test)]
mod tests {
    use super::parse_multistatus;

    #[test]
    fn a_collection_someone_else_can_read_is_known_from_its_server() {
        let shared = |properties: &str| {
            let body = format!(
                "<d:multistatus xmlns:d=\"DAV:\" xmlns:cs=\"http://calendarserver.org/ns/\"><d:response>\
                 <d:href>/work/</d:href><d:propstat><d:prop><d:current-user-principal><d:href>/me/</d:href>\
                 </d:current-user-principal>{properties}</d:prop></d:propstat></d:response></d:multistatus>"
            );
            let status = parse_multistatus(&body).expect("XML");
            status.entries[0].shared("https://fjord.example/work/")
        };
        let owner = |path: &str| format!("<d:owner><d:href>{path}</d:href></d:owner>");
        assert!(!shared(""));
        assert!(!shared(&owner("https://fjord.example/me/")));
        assert!(shared(&owner("/ann/")));
        assert!(!shared("<d:share-access><d:not-shared/></d:share-access>"));
        assert!(shared("<d:share-access><d:shared-owner/></d:share-access>"));
        assert!(shared(
            "<d:invite><d:sharee><d:href>mailto:ann@fjord.example</d:href></d:sharee></d:invite>"
        ));
        assert!(shared(
            "<cs:invite><cs:user><d:href>/ann/</d:href></cs:user></cs:invite>"
        ));
    }
}
