use std::num::NonZeroU16;
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::time::{MissedTickBehavior, interval};
use vnc::{Credentials, PixelFormat, VncConnector, VncError, VncEvent, X11Event};

pub(crate) struct ConnectionRequest {
    pub(crate) address: String,
    pub(crate) port: NonZeroU16,
    pub(crate) credentials: Credentials,
}

pub(crate) struct Connection {
    pub(crate) input: Sender<X11Event>,
    pub(crate) events: Receiver<VncEvent>,
}

impl Connection {
    pub(crate) fn spawn(request: ConnectionRequest, runtime: &Handle) -> Self {
        let (event_tx, events) = channel(128);
        let (input, input_rx) = channel(128);

        runtime.spawn(async move {
            let run = request.run(input_rx, &event_tx);
            let result = tokio::select! {
                _ = event_tx.closed() => return,
                result = run => result,
            };
            if let Err(error) = result {
                tracing::error!("VNC connection failed: {error}");
                let _ = event_tx.send(VncEvent::Error(error.to_string())).await;
            }
        });

        Self { input, events }
    }
}

impl ConnectionRequest {
    async fn run(
        self,
        mut input: Receiver<X11Event>,
        events: &Sender<VncEvent>,
    ) -> Result<(), VncError> {
        let endpoint = (self.address.as_str(), self.port.get());
        let stream = TcpStream::connect(endpoint).await?;
        let client = VncConnector::new(stream)
            .allow_shared(true)
            .set_credentials(self.credentials)
            .set_pixel_format(PixelFormat::rgba())
            .build()?
            .try_start()
            .await?
            .finish()?;

        let mut refresh = interval(Duration::from_millis(16));
        refresh.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = refresh.tick() => client.input(X11Event::Refresh).await?,
                event = input.recv() => {
                    let Some(event) = event else { return Ok(()) };
                    client.input(event).await?;
                }
                event = client.recv_event() => events.send(event?).await?,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use vnc::ClientKeyEvent;

    #[tokio::test]
    async fn dropping_connection_cancels_pending_handshake() {
        let exercise = async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let address = listener.local_addr().unwrap();
            let request = ConnectionRequest {
                address: address.ip().to_string(),
                port: NonZeroU16::new(address.port()).unwrap(),
                credentials: Credentials::default(),
            };
            let connection = Connection::spawn(request, &Handle::current());
            let input = connection.input.clone();
            let (mut server, _) = listener.accept().await.unwrap();

            drop(connection);

            assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            input.closed().await;
        };
        timeout(Duration::from_secs(3), exercise).await.unwrap();
    }

    #[tokio::test]
    async fn idle_connection_sends_input_and_reports_remote_disconnect() {
        let exercise = async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let address = listener.local_addr().unwrap();
            let request = ConnectionRequest {
                address: address.ip().to_string(),
                port: NonZeroU16::new(address.port()).unwrap(),
                credentials: Credentials::default(),
            };
            let mut connection = Connection::spawn(request, &Handle::current());
            let (mut server, _) = listener.accept().await.unwrap();
            let fixture = include_bytes!("../../tests/fixtures/tight-gradient-rgb888.bin");
            server.write_all(fixture).await.unwrap();

            let resolution = connection.events.recv().await.unwrap();
            assert!(matches!(resolution, VncEvent::SetResolution(_)));
            let image = connection.events.recv().await.unwrap();
            assert!(matches!(image, VncEvent::RawImage(_, _)));

            let mut version = [0; 12];
            server.read_exact(&mut version).await.unwrap();
            assert_eq!(&version, b"RFB 003.008\n");
            assert_eq!(server.read_u8().await.unwrap(), 1);
            assert_eq!(server.read_u8().await.unwrap(), 1);

            let key = ClientKeyEvent {
                keycode: 0xff0d,
                down: true,
            };
            connection
                .input
                .send(X11Event::KeyEvent(key))
                .await
                .unwrap();

            loop {
                let message = server.read_u8().await.unwrap();
                let payload_len = match message {
                    0 => 19,
                    2 => {
                        server.read_u8().await.unwrap();
                        usize::from(server.read_u16().await.unwrap()) * 4
                    }
                    3 => 9,
                    4 => break,
                    other => panic!("Unexpected client message: {other}"),
                };
                let mut payload = vec![0; payload_len];
                server.read_exact(&mut payload).await.unwrap();
            }

            let mut key_payload = [0; 7];
            server.read_exact(&mut key_payload).await.unwrap();
            assert_eq!(key_payload, [1, 0, 0, 0, 0, 0xff, 0x0d]);
            drop(server);

            let event = connection.events.recv().await.unwrap();
            assert!(matches!(event, VncEvent::Error(_)));
            assert!(connection.events.recv().await.is_none());
        };
        timeout(Duration::from_secs(3), exercise).await.unwrap();
    }
}
