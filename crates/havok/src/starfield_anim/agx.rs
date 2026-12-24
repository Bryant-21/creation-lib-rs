use std::path::Path;

use crate::error::{HavokError, HavokResult};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgxNode {
    pub node_type: String,
    pub name: String,
    pub guid: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgxData {
    pub name: String,
    pub category: String,
    pub node_classes: Vec<String>,
    pub nodes: Vec<AgxNode>,
    pub variables: Vec<String>,
    pub events: Vec<String>,
    pub sequences: Vec<String>,
    pub tag_names: Vec<String>,
    pub graph_refs: Vec<String>,
}

pub fn parse_agx(path: &Path) -> HavokResult<AgxData> {
    let text = source_vfs::read_to_string(path).map_err(|source| HavokError::Io {
        path: path.display().to_string(),
        operation: "read Starfield behavior graph",
        source,
    })?;
    parse_agx_str(&text)
}

/// Names live in `property_sheet`s: two-column Property/Value sheets hold one labelled row per setting, wider sheets are tables
/// whose column headers label each cell. Sheets also sit inside nested `<graph>`s and transition `<link>`s, so every sheet is scanned.
pub fn parse_agx_str(text: &str) -> HavokResult<AgxData> {
    let doc = roxmltree::Document::parse(text)
        .map_err(|err| HavokError::InvalidInput(format!("invalid .agx XML: {err}")))?;
    let root = doc.root_element();

    let mut data = AgxData {
        name: child_text(root, "Name").unwrap_or_default(),
        category: child_text(root, "Category").unwrap_or_default(),
        ..AgxData::default()
    };

    for node_el in root
        .descendants()
        .filter(|n| n.has_tag_name("node") && child_text(*n, "node_type").is_some())
    {
        let node = AgxNode {
            node_type: child_text(node_el, "node_type").unwrap_or_default(),
            name: child_text(node_el, "name").unwrap_or_default(),
            guid: child_text(node_el, "guid").unwrap_or_default(),
        };
        push_unique(&mut data.node_classes, node.node_type.clone());
        data.nodes.push(node);
    }

    for sheet in root
        .descendants()
        .filter(|n| n.has_tag_name("property_sheet"))
    {
        let headers: Vec<String> = children(sheet, "column")
            .map(|c| child_text(c, "header").unwrap_or_default())
            .collect();
        let key_value = headers == ["Property", "Value"];
        for row in children(sheet, "row") {
            let values: Vec<String> = children(row, "prop")
                .map(|p| child_text(p, "value").unwrap_or_default())
                .collect();
            if key_value {
                if let [label, value] = values.as_slice() {
                    data.add(label, value);
                }
            } else {
                for (header, value) in headers.iter().zip(&values) {
                    data.add(header, value);
                }
            }
        }
    }
    Ok(data)
}

impl AgxData {
    fn add(&mut self, label: &str, value: &str) {
        let list = match label {
            "Variable Name" => &mut self.variables,
            "Event" => &mut self.events,
            "Sequence Name" => &mut self.sequences,
            // Directional selectors and enumerated pickers name tags in "Forward Tag Name", "Tag Name", ... columns.
            "TagName" => &mut self.tag_names,
            _ if label.ends_with("Tag Name") => &mut self.tag_names,
            "Graph Ref" => &mut self.graph_refs,
            _ => return,
        };
        if !value.is_empty() {
            push_unique(list, value.to_owned());
        }
    }
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !value.is_empty() && !list.contains(&value) {
        list.push(value);
    }
}

fn children<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    tag: &'static str,
) -> impl Iterator<Item = roxmltree::Node<'a, 'input>> {
    node.children().filter(move |child| child.has_tag_name(tag))
}

fn child_text(node: roxmltree::Node<'_, '_>, tag: &str) -> Option<String> {
    node.children()
        .find(|child| child.has_tag_name(tag))
        .and_then(|child| child.text())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRAPH: &str = r#"<root>
<Name>Data\Meshes\AnimTextData\Tables\Graphs\Sample.agx</Name>
<node>
	<node_type>NT_STATE_MACHINE_EMBEDDED</node_type>
	<name>State Machine Embedded</name>
	<guid>g1</guid>
<graph>
<node>
	<node_type>NT_ANIMATION_NODE</node_type>
	<name>Animation</name>
	<guid>g2</guid>
	<input> <name></name> <id>2</id> <idx>0</idx>
		<link>
			<node>1</node> <output>0</output> <hidden>False</hidden>
	<property_sheet>
		<num_columns>2</num_columns>
		<column> <header>Property</header> <types>5</types> </column>
		<column> <header>Value</header> <types>5</types> </column>
		<row>
			<prop> <type>2</type> <value>Event</value> </prop>
			<prop> <type>2</type> <value>DynamicCameraShot</value> </prop>
		</row>
	</property_sheet>
		</link>
	</input>
	<property_sheet>
		<num_columns>2</num_columns>
		<column> <header>Property</header> <types>5</types> </column>
		<column> <header>Value</header> <types>5</types> </column>
		<row>
			<prop> <type>2</type> <value>TagName</value> </prop>
			<prop> <type>2</type> <value>Idle</value> </prop>
		</row>
		<row>
			<prop> <type>2</type> <value>Variable Name</value> </prop>
			<prop> <type>0</type> <value>iIsPlayer</value> </prop>
		</row>
	</property_sheet>
	<property_sheet>
		<num_columns>3</num_columns>
		<column> <header></header> <types>2</types> </column>
		<column> <header>Variable Name</header> <types>2</types> </column>
		<column> <header>Assigned Value</header> <types>1</types> </column>
		<row>
			<prop> <type>2</type> <value>0</value> </prop>
			<prop> <type>2</type> <value>AnimSpeed</value> </prop>
			<prop> <type>1</type> <value>1</value> </prop>
		</row>
	</property_sheet>
</node>
<node>
	<node_type>NT_GRAPH_REF</node_type>
	<name>Graph Reference</name>
	<guid>g3</guid>
	<property_sheet>
		<num_columns>2</num_columns>
		<column> <header>Property</header> <types>5</types> </column>
		<column> <header>Value</header> <types>5</types> </column>
		<row>
			<prop> <type>2</type> <value>Graph Ref</value> </prop>
			<prop> <type>2</type> <value>TwoStages</value> </prop>
		</row>
	</property_sheet>
</node>
</graph>
</node>
</root>"#;

    #[test]
    fn reads_names_from_nested_nodes_and_property_sheets() {
        let graph = parse_agx_str(GRAPH).unwrap();

        assert_eq!(
            graph.name,
            r"Data\Meshes\AnimTextData\Tables\Graphs\Sample.agx"
        );
        assert_eq!(graph.nodes.len(), 3);
        assert_eq!(
            graph.node_classes,
            [
                "NT_STATE_MACHINE_EMBEDDED",
                "NT_ANIMATION_NODE",
                "NT_GRAPH_REF"
            ]
        );
        assert_eq!(graph.events, ["DynamicCameraShot"]);
        assert_eq!(graph.tag_names, ["Idle"]);
        assert_eq!(graph.variables, ["iIsPlayer", "AnimSpeed"]);
        assert_eq!(graph.graph_refs, ["TwoStages"]);
    }

}
