use aw_models::Bucket;

/// Finds the bucket which starts with the specified string, and optionally matches a hostname.
///
/// An exact id match wins. Otherwise, when several buckets match the prefix, the choice is
/// deterministic and independent of the iteration order of `buckets`: the one with the smallest
/// (hostname, id). Separate prefix lookups (e.g. window and AFK) agree on a host only when their
/// smallest matching hostname is the same. For example, if hostA has only a window bucket and
/// hostB has both, window selects hostA and AFK selects hostB. Use a hostname filter to require
/// lookups to select the same host.
pub fn find_bucket<'a>(
    bucket_filter: &str,
    hostname_filter: &Option<String>,
    buckets: impl IntoIterator<Item = &'a Bucket>,
) -> Option<String> {
    let mut prefix_match: Option<(&str, &str)> = None; // (hostname, id)
    for bucket in buckets {
        if bucket.id.starts_with(bucket_filter) {
            let hostname_matches = match hostname_filter {
                Some(hostname) => hostname == &bucket.hostname,
                None => true,
            };

            if hostname_matches {
                if bucket.id == bucket_filter {
                    // Exact match, return immediately
                    return Some(bucket.id.to_string());
                }
                let candidate = (bucket.hostname.as_str(), bucket.id.as_str());
                if prefix_match.is_none_or(|best| candidate < best) {
                    prefix_match = Some(candidate);
                }
            }
        }
    }
    prefix_match.map(|(_, id)| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::find_bucket;
    use aw_models::Bucket;
    use aw_models::BucketMetadata;

    #[test]
    fn test_find_bucket() {
        let expected_bucketname = "aw-datastore-test_test-host".to_string();
        let expected_hostname = "testhost".to_string();
        let b1 = Bucket {
            bid: None,
            id: "no match".to_string(),
            _type: "type".to_string(),
            hostname: expected_hostname,
            client: "testclient".to_string(),
            device_id: "local".to_string(),
            created: None,
            data: json_map! {},
            metadata: BucketMetadata::default(),
            events: None,
            last_updated: None,
        };
        let mut b2 = b1.clone();
        b2.id = expected_bucketname.clone();
        let b3 = b1.clone();

        let buckets = vec![b1.clone(), b2, b3.clone()];

        // Check that it correctly finds bucket
        let res = find_bucket("aw-datastore-test", &Some("testhost".to_string()), &buckets);
        assert_eq!(res, Some(expected_bucketname));

        // Check that it doesn't find a bucket for an unavailable hostname
        let res = find_bucket(
            "aw-datastore-test",
            &Some("unavailablehost".to_string()),
            &buckets,
        );
        assert_eq!(res, None);

        // Check that it doesn't find a bucket for any hostname
        let buckets = vec![b1, b3];
        let res = find_bucket("aw-datastore-test", &None, &buckets);
        assert_eq!(res, None);
    }

    fn bucket(id: &str, hostname: &str) -> Bucket {
        Bucket {
            bid: None,
            id: id.to_string(),
            _type: "type".to_string(),
            hostname: hostname.to_string(),
            client: "testclient".to_string(),
            created: None,
            data: json_map! {},
            metadata: BucketMetadata::default(),
            events: None,
            last_updated: None,
        }
    }

    /// ActivityWatch/aw-server-rust#912: with several hosts sharing a prefix the result used to
    /// depend on the order buckets were iterated in (a HashMap in the server).
    #[test]
    fn test_find_bucket_is_independent_of_iteration_order() {
        let all = vec![
            bucket("aw-watcher-window_hostB", "hostB"),
            bucket("aw-watcher-afk_hostB", "hostB"),
            bucket("aw-watcher-window_hostA", "hostA"),
            bucket("aw-watcher-afk_hostA", "hostA"),
            bucket("aw-watcher-window_hostC", "hostC"),
            bucket("aw-watcher-afk_hostC", "hostC"),
        ];
        // Every rotation and the reverse of the list must give the same answer, and window and
        // AFK must agree on the host.
        let mut orders: Vec<Vec<Bucket>> = (0..all.len())
            .map(|k| {
                let mut v = all.clone();
                v.rotate_left(k);
                v
            })
            .collect();
        orders.push(all.iter().rev().cloned().collect());
        for order in &orders {
            let w = find_bucket("aw-watcher-window_", &None, order);
            let a = find_bucket("aw-watcher-afk_", &None, order);
            assert_eq!(w.as_deref(), Some("aw-watcher-window_hostA"));
            assert_eq!(a.as_deref(), Some("aw-watcher-afk_hostA"));
        }
    }

    #[test]
    fn test_find_bucket_partial_pairs_can_select_different_hosts() {
        let mut buckets = vec![
            bucket("aw-watcher-window_hostA", "hostA"),
            bucket("aw-watcher-window_hostB", "hostB"),
            bucket("aw-watcher-afk_hostB", "hostB"),
        ];
        for _ in 0..2 {
            assert_eq!(
                find_bucket("aw-watcher-window_", &None, &buckets).as_deref(),
                Some("aw-watcher-window_hostA")
            );
            assert_eq!(
                find_bucket("aw-watcher-afk_", &None, &buckets).as_deref(),
                Some("aw-watcher-afk_hostB")
            );
            buckets.reverse();
        }
    }

    #[test]
    fn test_find_bucket_exact_match_and_hostname_filter_still_win() {
        let mut buckets = vec![
            bucket("aw-watcher-window_hostB", "hostB"),
            bucket("aw-watcher-window_hostA", "hostA"),
            // Competes with the exact id above and sorts before it by hostname.
            bucket("aw-watcher-window_hostB_extra", "hostA"),
        ];
        for _ in 0..2 {
            assert_eq!(
                find_bucket("aw-watcher-window_hostB", &None, &buckets).as_deref(),
                Some("aw-watcher-window_hostB")
            );
            assert_eq!(
                find_bucket("aw-watcher-window_", &Some("hostB".to_string()), &buckets).as_deref(),
                Some("aw-watcher-window_hostB")
            );
            buckets.reverse();
        }
    }
}
