//! Receive-only, out-of-band negotiated WebRTC data channels over the same
//! authenticated DTLS transport as SRTP. No DCEP or second network endpoint.
use dimpl::Dtls;
use sctp_proto::{
    Association, AssociationHandle, DatagramEvent, Endpoint, EndpointConfig, Event, Payload,
    PayloadProtocolIdentifier as Ppi, ServerConfig, StreamEvent, TransportConfig,
};
use std::{collections::VecDeque, net::SocketAddr, sync::Arc, time::Instant};

const MAX_MESSAGE: u32 = 4096;

pub(crate) struct Channels {
    endpoint: Endpoint,
    association: Option<(AssociationHandle, Association)>,
    pending: VecDeque<(u16, Vec<u8>)>,
}

impl Channels {
    pub fn new() -> Box<Self> {
        let mut config = EndpointConfig::default();
        config.max_payload_size(1050);
        let mut server = ServerConfig::default();
        server.transport = Arc::new(
            TransportConfig::default()
                .with_max_receive_buffer_size(64 * 1024)
                .with_max_send_message_size(MAX_MESSAGE)
                .with_max_receive_message_size(MAX_MESSAGE)
                .with_max_num_inbound_streams(4)
                .with_max_num_outbound_streams(4),
        );
        Box::new(Self {
            endpoint: Endpoint::new(Arc::new(config), Some(Arc::new(server))),
            association: None,
            pending: VecDeque::new(),
        })
    }

    pub fn receive(&mut self, now: Instant, peer: SocketAddr, bytes: Vec<u8>) {
        let Some((id, event)) = self.endpoint.handle(now, peer, None, None, bytes.into()) else {
            return;
        };
        match event {
            DatagramEvent::NewAssociation(association) if self.association.is_none() => {
                self.endpoint.reject_new_associations();
                self.association = Some((id, association));
            }
            DatagramEvent::AssociationEvent(event) => {
                if let Some((current, association)) = &mut self.association
                    && *current == id
                {
                    association.handle_event(event);
                }
            }
            _ => {}
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.association.as_ref()?.1.poll_timeout()
    }

    pub fn take(&mut self) -> Option<(u16, Vec<u8>)> {
        self.pending.pop_front()
    }

    // Limit failures to SCTP. The host can continue signaling over its
    // original WebSocket and the authenticated media tracks stay up.
    pub fn drive(&mut self, now: Instant, dtls: &mut Dtls) -> Result<bool, ()> {
        if let Some((handle, assoc)) = &mut self.association {
            if assoc.poll_timeout().is_some_and(|t| t <= now) {
                assoc.handle_timeout(now);
            }
            while let Some(event) = assoc.poll_endpoint_event() {
                if let Some(reply) = self.endpoint.handle_event(*handle, event) {
                    assoc.handle_event(reply);
                }
            }
            while let Some(event) = assoc.poll() {
                match event {
                    Event::AssociationLost { .. } => return Err(()),
                    Event::Stream(StreamEvent::Opened { id } | StreamEvent::Readable { id }) => {
                        while assoc.accept_stream().is_some() {}
                        let Ok(mut stream) = assoc.stream(id) else {
                            continue;
                        };
                        while let Ok(Some(chunks)) = stream.read() {
                            if !matches!(id, 0 | 2)
                                || !matches!(chunks.ppi, Ppi::String | Ppi::Binary)
                            {
                                continue;
                            }
                            if self.pending.len() >= 64 || chunks.len() > MAX_MESSAGE as usize {
                                return Err(());
                            }
                            let mut data = vec![0; chunks.len()];
                            chunks.read(&mut data).map_err(|_| ())?;
                            self.pending.push_back((id, data));
                        }
                    }
                    _ => {}
                }
            }
        }
        let next = self
            .endpoint
            .poll_transmit()
            .or_else(|| self.association.as_mut()?.1.poll_transmit(now));
        if let Some(tx) = next
            && let Payload::RawEncode(packets) = tx.payload
        {
            for bytes in packets {
                dtls.send_application_data(&bytes).map_err(|_| ())?;
            }
            return Ok(true);
        }
        Ok(false)
    }
}
