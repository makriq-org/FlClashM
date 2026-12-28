//! Bound each ByeDPI test to a public address, retain the origin for TLS,
//! and never let a redirect or a second DNS lookup change its destination.
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use crate::{HttpRouteDecision, RustlsHttpClient, Socks5Endpoint};
use flclashm_compiler::{is_public_ip, validate_public_url};
use hickory_proto::{
    op::{Message, MessageType, Query, ResponseCode},
    rr::{Name, RData, RecordType},
};
use url::Url;

fn public_address(host: &str) -> Option<IpAddr> {
    (host.trim_matches(['[', ']']), 0)
        .to_socket_addrs()
        .ok()?
        .map(|s| s.ip())
        .find(|ip| is_public_ip(*ip))
}

fn answer(query: &Message, bytes: &[u8]) -> Result<Option<IpAddr>, ()> {
    let Ok(response) = Message::from_vec(bytes) else {
        return Ok(None);
    };
    if response.queries != query.queries
        || response.metadata.message_type != MessageType::Response
        || response.metadata.id != query.metadata.id
        || response.metadata.response_code != ResponseCode::NoError
    {
        return Ok(None);
    }
    let mut private = false;
    for record in response.answers {
        let ip = match record.data {
            RData::A(a) => IpAddr::V4(a.0),
            RData::AAAA(a) => IpAddr::V6(a.0),
            _ => continue,
        };
        if is_public_ip(ip) {
            return Ok(Some(ip));
        }
        private = true;
    }
    if private { Err(()) } else { Ok(None) }
}

impl RustlsHttpClient {
    fn pinned(&self, ip: IpAddr, proxy: Option<Socks5Endpoint>) -> Self {
        self.with_same_tls_and_route(Some(Arc::new(move || HttpRouteDecision::Pinned {
            ip,
            proxy: proxy.clone(),
        })))
    }

    fn strategy_address(
        &self,
        host: &str,
        resolvers: &[String],
        cancel: &Arc<AtomicBool>,
    ) -> Option<IpAddr> {
        if let Ok(ip) = host.trim_matches(['[', ']']).parse() {
            return is_public_ip(ip).then_some(ip);
        }
        let mut query = Message::query();
        query.metadata.recursion_desired = true;
        query.add_query(Query::query(Name::from_ascii(host).ok()?, RecordType::A));
        let body = query.to_vec().ok()?;
        for resolver in resolvers {
            if cancel.load(Ordering::SeqCst) {
                return None;
            }
            if resolver == "system" {
                break;
            }
            let Ok(url) = Url::parse(resolver) else {
                continue;
            };
            if url.scheme() != "https" || validate_public_url(resolver).is_err() {
                continue;
            }
            let Some(ip) = url.host_str().and_then(public_address) else {
                continue;
            };
            let agent =
                self.pinned(ip, None)
                    .build_agent(Duration::from_secs(2), 0, Some(cancel.clone()));
            let Ok(mut response) = agent
                .post(resolver)
                .header("Content-Type", "application/dns-message")
                .header("Accept", "application/dns-message")
                .send(body.as_slice())
            else {
                continue;
            };
            if response.status() != 200 {
                continue;
            }
            let Ok(bytes) = response.body_mut().with_config().limit(65535).read_to_vec() else {
                continue;
            };
            // A private-only answer must not lead to a system DNS retry.
            match answer(&query, &bytes) {
                Ok(Some(ip)) => return Some(ip),
                Err(()) => return None,
                Ok(None) => {}
            }
        }
        public_address(host)
    }

    pub fn probe_strategy_url(
        &self,
        endpoint: &Socks5Endpoint,
        address: &str,
        resolvers: &[String],
        cancel: Arc<AtomicBool>,
    ) -> bool {
        if cancel.load(Ordering::SeqCst) || validate_public_url(address).is_err() {
            return false;
        }
        let Ok(url) = Url::parse(address) else {
            return false;
        };
        let Some(ip) = url
            .host_str()
            .and_then(|h| self.strategy_address(h, resolvers, &cancel))
        else {
            return false;
        };
        let agent = self.pinned(ip, Some(endpoint.clone())).build_agent(
            Duration::from_secs(5),
            0,
            Some(cancel),
        );
        let Ok(response) = agent
            .get(address)
            .header("Accept-Encoding", "identity")
            .call()
        else {
            return false;
        };
        let success = url.scheme() == "https" || response.status().is_success();
        success
            && std::io::copy(
                &mut response.into_body().into_reader().take(16384),
                &mut std::io::sink(),
            )
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::rr::{Record, rdata::A};

    #[test]
    fn rejects_private_dns_answers_and_mismatched_questions() {
        let name = Name::from_ascii("example.org.").unwrap();
        let mut query = Message::query();
        query.add_query(Query::query(name.clone(), RecordType::A));
        let mut response = query.clone();
        response.metadata.message_type = MessageType::Response;
        response.add_answer(Record::from_rdata(
            name.clone(),
            60,
            RData::A(A::new(127, 0, 0, 1)),
        ));
        assert_eq!(answer(&query, &response.to_vec().unwrap()), Err(()));
        response.add_answer(Record::from_rdata(name, 60, RData::A(A::new(1, 1, 1, 1))));
        assert_eq!(
            answer(&query, &response.to_vec().unwrap()),
            Ok(Some("1.1.1.1".parse().unwrap()))
        );
        response.queries.clear();
        assert_eq!(answer(&query, &response.to_vec().unwrap()), Ok(None));
    }
}
