use std::{net::SocketAddr, sync::Arc};

use async_trait::async_trait;
use turn::{
    Error,
    relay::{RelayAddressGenerator, relay_range::RelayAddressGeneratorRanges},
};
use util::Conn;

pub(super) struct PortRangeRelayAddressGenerator {
    inner: RelayAddressGeneratorRanges,
}

impl PortRangeRelayAddressGenerator {
    pub(super) fn new(inner: RelayAddressGeneratorRanges) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl RelayAddressGenerator for PortRangeRelayAddressGenerator {
    fn validate(&self) -> Result<(), Error> {
        self.inner.validate()
    }

    async fn allocate_conn(
        &self,
        use_ipv4: bool,
        requested_port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), Error> {
        if requested_port != 0
            && !(self.inner.min_port..=self.inner.max_port).contains(&requested_port)
        {
            return Err(Error::Other(
                "requested TURN relay port is outside the configured range".into(),
            ));
        }
        self.inner.allocate_conn(use_ipv4, requested_port).await
    }
}
