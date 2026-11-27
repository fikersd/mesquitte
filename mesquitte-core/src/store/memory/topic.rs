use std::{io, sync::Arc};

use foldhash::HashMap;
use mqtt_codec_kit::common::{
    LEVEL_SEP, MATCH_ALL_STR, MATCH_DOLLAR_STR, MATCH_ONE_STR, QualityOfService, TopicFilter,
    TopicName,
};
use parking_lot::RwLock;

use crate::store::topic::{TopicContent, TopicStore};

#[derive(Debug, Default)]
pub struct TopicMemoryStore {
    root: Arc<RwLock<TopicNode>>,
}

impl TopicStore for TopicMemoryStore {
    async fn match_topic(&self, topic_name: &TopicName) -> io::Result<Vec<TopicContent>> {
        if topic_name.starts_with(MATCH_DOLLAR_STR) {
            return Ok(Vec::new());
        }

        let topic_levels: Vec<&str> = topic_name.split(LEVEL_SEP).collect();
        let contents = self.root.read().match_topic(&topic_levels);
        Ok(contents)
    }

    async fn subscribe(
        &self,
        client_id: &str,
        topic_filter: &TopicFilter,
        qos: QualityOfService,
    ) -> io::Result<()> {
        let (group, levels) = match topic_filter.shared_info() {
            Some((g, t)) => {
                let l: Vec<&str> = t.split(LEVEL_SEP).collect();
                (Some(g), l)
            }
            None => (None, topic_filter.split(LEVEL_SEP).collect()),
        };

        let mut current_node = self.root.clone();
        for lv in &levels {
            let temp = {
                current_node
                    .write()
                    .children
                    .entry(lv.to_string())
                    .or_default()
                    .clone()
            };
            current_node = temp;
        }

        let mut node_write_guard = current_node.write();
        node_write_guard.topic_content.topic_filter = Some(topic_filter.to_string());
        match group {
            Some(g) => {
                node_write_guard
                    .topic_content
                    .shared_clients
                    .entry(g.to_string())
                    .or_default()
                    .insert(client_id.to_string(), qos);
                node_write_guard
                    .topic_content
                    .shared_client_filters
                    .entry(g.to_string())
                    .or_default()
                    .insert(client_id.to_string(), topic_filter.to_string());
            }
            None => {
                node_write_guard
                    .topic_content
                    .clients
                    .insert(client_id.to_string(), qos);
                node_write_guard
                    .topic_content
                    .client_filters
                    .insert(client_id.to_string(), topic_filter.to_string());
            }
        }
        Ok(())
    }

    async fn unsubscribe(&self, client_id: &str, topic_filter: &TopicFilter) -> io::Result<bool> {
        let (group, levels) = match topic_filter.shared_info() {
            Some((group, topic)) => (Some(group), topic.split(LEVEL_SEP)),
            None => (None, topic_filter.split(LEVEL_SEP)),
        };

        let mut current_node = self.root.clone();
        let mut parent_stack = Vec::new();
        for lv in levels {
            let temp = {
                if let Some(child) = current_node.read().children.get(lv) {
                    child.clone()
                } else {
                    return Ok(false);
                }
            };
            parent_stack.push((current_node.clone(), lv.to_string()));
            current_node = temp;
        }

        {
            let mut node = current_node.write();
            match group {
                Some(group) => {
                    let remove_group = match node.topic_content.shared_clients.get_mut(group) {
                        Some(clients) => {
                            clients.retain(|k, _| k != client_id);
                            clients.is_empty()
                        }
                        None => false,
                    };
                    if remove_group {
                        node.topic_content.shared_clients.remove(group);
                    }
                    let remove_filters =
                        match node.topic_content.shared_client_filters.get_mut(group) {
                            Some(filters) => {
                                filters.remove(client_id);
                                filters.is_empty()
                            }
                            None => false,
                        };
                    if remove_filters {
                        node.topic_content.shared_client_filters.remove(group);
                    }
                }
                None => {
                    node.topic_content.clients.retain(|k, _| k != client_id);
                    node.topic_content.client_filters.remove(client_id);
                }
            }
        }

        let need_cleanup = {
            let c = current_node.read();
            c.children.is_empty() && c.topic_content.is_empty()
        };
        if need_cleanup {
            while let Some((parent, level)) = parent_stack.pop() {
                let mut parent_write_guard = parent.write();
                parent_write_guard.children.remove(&level);

                if !parent_write_guard.children.is_empty()
                    || !parent_write_guard.topic_content.clients.is_empty()
                    || !parent_write_guard.topic_content.shared_clients.is_empty()
                {
                    break;
                }
            }
        }
        Ok(true)
    }
}

#[derive(Debug, Default)]
struct TopicNode {
    children: HashMap<String, Arc<RwLock<TopicNode>>>,
    topic_content: TopicContent,
}

impl TopicContent {
    fn is_empty(&self) -> bool {
        self.clients.is_empty()
            && self.shared_clients.is_empty()
            && self.client_filters.is_empty()
            && self.shared_client_filters.is_empty()
    }
}

impl TopicNode {
    fn match_topic(&self, topic_slice: &[&str]) -> Vec<TopicContent> {
        let mut contents = Vec::new();
        if topic_slice.is_empty() {
            if !self.topic_content.is_empty() {
                contents.push(self.topic_content.clone());
            }

            if let Some(child) = self.children.get(MATCH_ALL_STR) {
                contents.extend(child.read().collect_all_contents());
            }
            return contents;
        }

        // Exact match
        if let Some(child) = self.children.get(topic_slice[0]) {
            contents.extend(child.read().match_topic(&topic_slice[1..]));
        }

        // Single-level wildcard '+'
        if let Some(child) = self.children.get(MATCH_ONE_STR) {
            contents.extend(child.read().match_topic(&topic_slice[1..]));
        }

        if let Some(child) = self.children.get(MATCH_ALL_STR) {
            contents.extend(child.read().collect_all_contents());
        }
        contents
    }

    fn collect_all_contents(&self) -> Vec<TopicContent> {
        let mut contents = Vec::new();
        contents.push(self.topic_content.clone());
        for child in self.children.values() {
            contents.extend(child.read().collect_all_contents());
        }
        contents
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keeps_shared_and_nonshared_filters_separately() {
        let store = TopicMemoryStore::default();
        let filter = TopicFilter::new("$share/g/sport/#").unwrap();
        let plain = TopicFilter::new("sport/#").unwrap();
        store
            .subscribe("client", &filter, QualityOfService::Level1)
            .await
            .unwrap();
        store
            .subscribe("client", &plain, QualityOfService::Level0)
            .await
            .unwrap();

        let matches = store
            .match_topic(&TopicName::new("sport/tennis").unwrap())
            .await
            .unwrap();
        assert_eq!(matches.len(), 1);
        let content = &matches[0];
        assert_eq!(content.filter_for("client"), Some("sport/#"));
        assert_eq!(
            content.shared_filter_for("g", "client"),
            Some("$share/g/sport/#")
        );

        store.unsubscribe("client", &plain).await.unwrap();
        let matches = store
            .match_topic(&TopicName::new("sport/tennis").unwrap())
            .await
            .unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].filter_for("client"), None);
        assert_eq!(
            matches[0].shared_filter_for("g", "client"),
            Some("$share/g/sport/#")
        );
    }

    #[tokio::test]
    async fn stores_the_exact_filter_for_each_subscriber() {
        let store = TopicMemoryStore::default();
        store
            .subscribe(
                "exact",
                &TopicFilter::new("sport/tennis").unwrap(),
                QualityOfService::Level0,
            )
            .await
            .unwrap();
        store
            .subscribe(
                "wildcard",
                &TopicFilter::new("sport/+").unwrap(),
                QualityOfService::Level1,
            )
            .await
            .unwrap();

        let matches = store
            .match_topic(&TopicName::new("sport/tennis").unwrap())
            .await
            .unwrap();
        assert_eq!(matches.len(), 2);
        assert!(
            matches
                .iter()
                .any(|content| content.filter_for("exact") == Some("sport/tennis"))
        );
        assert!(
            matches
                .iter()
                .any(|content| content.filter_for("wildcard") == Some("sport/+"))
        );
    }
}
