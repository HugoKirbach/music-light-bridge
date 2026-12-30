//! Flux Entertainment : paquets HueStream v2, chiffrés en DTLS 1.2 (PSK),
//! envoyés au port UDP 2100 du bridge.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use webrtc_dtls::cipher_suite::CipherSuiteId;
use webrtc_dtls::config::Config;
use webrtc_dtls::conn::DTLSConn;

use super::api::{self, EntertainmentArea};
use super::snapshot::{Restored, Snapshot};
use crate::config::BridgeCredentials;

const PORT: u16 = 2100;
/// Hue recommande 50 à 60 paquets/s : le bridge relaie à ~25 Hz en Zigbee
/// et la redondance absorbe les pertes UDP.
pub const FRAME_PERIOD: Duration = Duration::from_micros(16_667);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Un envoi qui n'aboutit pas en 0,5 s est perdu : le flux est rouvert plutôt que d'attendre.
const WRITE_TIMEOUT: Duration = Duration::from_millis(500);
/// Le bridge ne prévient pas toujours quand il lâche un flux (coupure Wi-Fi de plus de 10 s,
/// redémarrage) : l'état de la zone est relu toutes les 5 s, et deux réponses « inactive » de
/// suite déclarent le flux perdu.
const STATUS_POLL: Duration = Duration::from_secs(5);
const INACTIVE_READS: u32 = 2;
const AREA_ID_LEN: usize = 36;
const HEADER_LEN: usize = 16 + AREA_ID_LEN;
const SEQUENCE_OFFSET: usize = 11;
const MAX_CHANNELS: usize = 20;

/// Couleur d'un canal en RGB 16 bits ; le bridge la ramène dans le gamut de l'ampoule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb {
    pub r: u16,
    pub g: u16,
    pub b: u16,
}

impl Rgb {
    pub const OFF: Self = Self { r: 0, g: 0, b: 0 };
    pub const WHITE: Self = Self { r: u16::MAX, g: u16::MAX, b: u16::MAX };

    /// Teinte, saturation et luminosité dans [0, 1] (la teinte boucle).
    pub fn from_hsv(h: f32, s: f32, v: f32) -> Self {
        let h = h.rem_euclid(1.0) * 6.0;
        let c = v * s;
        let x = c * (1.0 - (h % 2.0 - 1.0).abs());
        let (r, g, b) = match h as u32 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let m = v - c;
        let quantize = |u: f32| ((u + m).clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;
        Self { r: quantize(r), g: quantize(g), b: quantize(b) }
    }
}

pub struct HueStream {
    session: Session,
    /// Relit l'état de la zone sur le bridge et lève `inactive` s'il ne diffuse plus.
    watch: JoinHandle<()>,
    inactive: Arc<AtomicBool>,
    bridge: BridgeCredentials,
    area_id: String,
    packet: Vec<u8>,
    /// État des lampes avant le flux, rétabli à la fermeture.
    snapshot: Snapshot,
    /// La photo vient d'une session interrompue, et non de l'état actuel des lampes.
    pub resumed: bool,
}

impl HueStream {
    /// Photographie l'état des lampes, active le streaming sur la zone puis ouvre la session DTLS.
    pub async fn open(bridge: &BridgeCredentials, area: &EntertainmentArea) -> Result<Self> {
        if area.id.len() != AREA_ID_LEN {
            bail!("identifiant de zone inattendu : {}", area.id);
        }
        let (snapshot, resumed) = Snapshot::take(bridge, area).await.context("photo de l'état des lampes")?;
        let opened = match api::set_streaming(bridge, &area.id, true).await {
            Ok(()) => Session::connect(bridge).await,
            Err(e) => Err(e),
        };
        let session = match opened {
            Ok(session) => session,
            Err(e) => {
                // Le flux n'a rien envoyé : les lampes n'ont pas bougé, la photo est inutile.
                let _ = api::set_streaming(bridge, &area.id, false).await;
                if !resumed {
                    let _ = Snapshot::discard();
                }
                return Err(e);
            }
        };
        let inactive = Arc::new(AtomicBool::new(false));
        let watch = tokio::spawn(watch_status(bridge.clone(), area.id.clone(), inactive.clone()));
        Ok(Self {
            session,
            watch,
            inactive,
            bridge: bridge.clone(),
            area_id: area.id.clone(),
            packet: header(&area.id),
            snapshot,
            resumed,
        })
    }

    /// Couleur qui montre la lampe `light_id` comme sur la photo prise avant le flux.
    pub fn before_color(&self, light_id: &str) -> Option<Rgb> {
        self.snapshot.lights.iter().find(|light| light.id == light_id).map(|light| light.rgb())
    }

    /// Envoie une image ; une erreur signale un flux perdu, à rouvrir avec `reopen`.
    pub async fn send(&mut self, channels: &[(u8, Rgb)]) -> Result<()> {
        if self.inactive.load(Ordering::Relaxed) {
            bail!("le bridge ne diffuse plus la zone");
        }
        encode(&mut self.packet, channels);
        self.session.send(&self.packet).await
    }

    /// Rouvre le flux après une coupure (bridge redémarré, Wi-Fi perdu, streaming repris par une
    /// autre app) : réactive le streaming de la zone et refait la session DTLS. La photo des
    /// lampes prise à l'ouverture reste celle qui sera rétablie.
    pub async fn reopen(&mut self) -> Result<()> {
        self.session.close().await;
        api::set_streaming(&self.bridge, &self.area_id, true).await?;
        self.session = Session::connect(&self.bridge).await?;
        self.watch.abort();
        self.inactive.store(false, Ordering::Relaxed);
        self.watch = tokio::spawn(watch_status(self.bridge.clone(), self.area_id.clone(), self.inactive.clone()));
        Ok(())
    }

    /// Ferme la session DTLS, rend la main à l'app Hue et rétablit l'état d'avant le flux.
    pub async fn close(self) -> Result<Restored> {
        self.watch.abort();
        self.session.close().await;
        api::set_streaming(&self.bridge, &self.area_id, false).await?;
        self.snapshot
            .restore(&self.bridge)
            .await
            .context("état des lampes non rétabli, lance `dj-bridge restore`")
    }
}

/// En-tête HueStream v2, réutilisé pour tous les paquets de la session.
fn header(area_id: &str) -> Vec<u8> {
    let mut packet = Vec::with_capacity(HEADER_LEN + 7 * MAX_CHANNELS);
    packet.extend_from_slice(b"HueStream");
    packet.extend_from_slice(&[0x02, 0x00]); // version 2.0
    packet.push(0x00); // numéro de séquence (ignoré par le bridge)
    packet.extend_from_slice(&[0x00, 0x00]); // réservé
    packet.push(0x00); // espace couleur : RGB
    packet.push(0x00); // réservé
    packet.extend_from_slice(area_id.as_bytes());
    debug_assert_eq!(packet.len(), HEADER_LEN);
    packet
}

/// Remplace les canaux du paquet : identifiant puis R, G, B en 16 bits gros-boutiste.
fn encode(packet: &mut Vec<u8>, channels: &[(u8, Rgb)]) {
    packet.truncate(HEADER_LEN);
    packet[SEQUENCE_OFFSET] = packet[SEQUENCE_OFFSET].wrapping_add(1);
    for &(id, color) in channels.iter().take(MAX_CHANNELS) {
        packet.push(id);
        for value in [color.r, color.g, color.b] {
            packet.extend_from_slice(&value.to_be_bytes());
        }
    }
}

/// Session DTLS avec le bridge. Ce dernier peut la fermer de son côté (alerte DTLS) : la
/// bibliothèque arrête alors de lire mais accepte encore les envois, qui partent dans le vide et
/// laissent les lampes figées. Une tâche lit donc la session et note sa fin.
struct Session {
    conn: Arc<DTLSConn>,
    ended: Arc<AtomicBool>,
    reader: JoinHandle<()>,
}

impl Session {
    async fn connect(bridge: &BridgeCredentials) -> Result<Self> {
        let psk = hex::decode(&bridge.client_key).context("clientkey invalide")?;
        Self::connect_to((bridge.ip.as_str(), PORT), psk, bridge.app_key.as_bytes().to_vec()).await
    }

    async fn connect_to(addr: impl tokio::net::ToSocketAddrs, psk: Vec<u8>, identity: Vec<u8>) -> Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        socket.connect(addr).await?;
        let config = Config {
            // Identité PSK = clé d'application ; secret = clientkey décodée.
            psk: Some(Arc::new(
                move |_hint: &[u8]| -> Result<Vec<u8>, webrtc_dtls::Error> { Ok(psk.clone()) },
            )),
            psk_identity_hint: Some(identity),
            cipher_suites: vec![CipherSuiteId::Tls_Psk_With_Aes_128_Gcm_Sha256],
            ..Default::default()
        };
        let handshake = DTLSConn::new(Arc::new(socket), config, true, None);
        let conn = Arc::new(
            tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
                .await
                .context("handshake DTLS : pas de réponse du bridge")?
                .context("handshake DTLS refusé")?,
        );
        let ended = Arc::new(AtomicBool::new(false));
        let reader = tokio::spawn({
            let (conn, ended) = (conn.clone(), ended.clone());
            async move {
                let mut buf = vec![0u8; 2048];
                // Le bridge n'envoie rien d'autre : la lecture n'échoue qu'à la fin de la session.
                while conn.read(&mut buf, None).await.is_ok() {}
                ended.store(true, Ordering::Relaxed);
            }
        });
        Ok(Self { conn, ended, reader })
    }

    async fn send(&self, packet: &[u8]) -> Result<()> {
        if self.ended.load(Ordering::Relaxed) {
            bail!("session DTLS fermée par le bridge");
        }
        self.conn.write(packet, Some(WRITE_TIMEOUT)).await.context("envoi DTLS")?;
        Ok(())
    }

    async fn close(&self) {
        self.reader.abort();
        let _ = tokio::time::timeout(WRITE_TIMEOUT, self.conn.close()).await;
    }
}

/// Relit l'état de la zone : quand le bridge a lâché le flux sans rien dire, il la dit inactive.
/// Un bridge injoignable ne compte pas : l'envoi DTLS le signalera s'il échoue.
async fn watch_status(bridge: BridgeCredentials, area_id: String, inactive: Arc<AtomicBool>) {
    let mut reads = 0;
    // Le flux a été lâché sans être fermé : plus personne n'écoute.
    while Arc::strong_count(&inactive) > 1 {
        tokio::time::sleep(STATUS_POLL).await;
        match api::area_status(&bridge, &area_id).await {
            Ok(status) if status != "active" => reads += 1,
            Ok(_) => reads = 0,
            Err(_) => {}
        }
        if reads >= INACTIVE_READS {
            inactive.store(true, Ordering::Relaxed);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: &str = "1a8d99cc-967b-44f2-9202-43f976c0fa6b";

    #[test]
    fn header_follows_huestream_v2_layout() {
        let packet = header(AREA);
        assert_eq!(packet.len(), 52);
        assert_eq!(&packet[..9], b"HueStream");
        assert_eq!(&packet[9..11], &[0x02, 0x00]);
        assert_eq!(packet[14], 0x00, "espace couleur RGB");
        assert_eq!(&packet[16..], AREA.as_bytes());
    }

    #[test]
    fn channels_are_big_endian_and_replace_previous_ones() {
        let mut packet = header(AREA);
        encode(&mut packet, &[(0, Rgb { r: 0x1234, g: 0xABCD, b: 0x00FF }), (3, Rgb::WHITE)]);
        assert_eq!(&packet[52..], &[0, 0x12, 0x34, 0xAB, 0xCD, 0x00, 0xFF, 3, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(packet[SEQUENCE_OFFSET], 1);

        encode(&mut packet, &[(0, Rgb::OFF)]);
        assert_eq!(&packet[52..], &[0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(packet[SEQUENCE_OFFSET], 2);
    }

    /// Le bridge ferme la session de son côté : l'envoi suivant échoue, pour que le moteur
    /// rouvre le flux au lieu de laisser les lampes figées.
    #[tokio::test]
    async fn a_session_closed_by_the_bridge_is_noticed() {
        let psk = vec![0x42; 16];
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let client = tokio::spawn(Session::connect_to(addr, psk.clone(), b"appli".to_vec()));
        let (_, from) = server.peek_from(&mut [0; 2048]).await.unwrap();
        server.connect(from).await.unwrap();
        let config = Config {
            psk: Some(Arc::new(move |_: &[u8]| -> Result<Vec<u8>, webrtc_dtls::Error> { Ok(psk.clone()) })),
            cipher_suites: vec![CipherSuiteId::Tls_Psk_With_Aes_128_Gcm_Sha256],
            ..Default::default()
        };
        let bridge = DTLSConn::new(Arc::new(server), config, false, None).await.unwrap();
        let session = client.await.unwrap().unwrap();

        session.send(b"HueStream").await.unwrap();
        let mut buf = [0; 64];
        let n = bridge.read(&mut buf, Some(Duration::from_secs(1))).await.unwrap();
        assert_eq!(&buf[..n], b"HueStream");

        bridge.close().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(session.send(b"HueStream").await.is_err(), "la session fermée par le bridge doit être signalée");
        session.close().await;
    }

    #[test]
    fn hsv_primaries() {
        assert_eq!(Rgb::from_hsv(0.0, 1.0, 1.0), Rgb { r: u16::MAX, g: 0, b: 0 });
        assert_eq!(Rgb::from_hsv(1.0 / 3.0, 1.0, 1.0), Rgb { r: 0, g: u16::MAX, b: 0 });
        assert_eq!(Rgb::from_hsv(2.0 / 3.0, 1.0, 1.0), Rgb { r: 0, g: 0, b: u16::MAX });
        assert_eq!(Rgb::from_hsv(0.5, 0.0, 1.0), Rgb::WHITE);
        assert_eq!(Rgb::from_hsv(1.25, 1.0, 0.0), Rgb::OFF);
    }
}
