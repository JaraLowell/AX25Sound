use crate::modem::MAX_FRAME;
use anyhow::{Result, bail};
use std::{
    collections::VecDeque,
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
};

const FEND: u8 = 0xc0;
const FESC: u8 = 0xdb;
const TFEND: u8 = 0xdc;
const TFESC: u8 = 0xdd;
const MAX_CLIENTS: usize = 8;
const MAX_QUEUED_BYTES: usize = 128 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Data(Vec<u8>),
    TxDelay(u8),
    Persistence(u8),
    Slot(u8),
    TxTail(u8),
    FullDuplex(bool),
}

#[derive(Default)]
pub struct Parser {
    started: bool,
    escaped: bool,
    invalid: bool,
    bytes: Vec<u8>,
}

impl Parser {
    pub fn push(&mut self, byte: u8) -> Option<Result<Command>> {
        if byte == FEND {
            let result = if self.started && (self.invalid || self.escaped) {
                Some(Err(anyhow::anyhow!("Malformed or oversized KISS frame")))
            } else if self.started && !self.bytes.is_empty() {
                Some(parse_command(&self.bytes))
            } else {
                None
            };
            self.started = true;
            self.escaped = false;
            self.invalid = false;
            self.bytes.clear();
            return result;
        }
        if !self.started || self.invalid {
            return None;
        }
        let byte = if self.escaped {
            self.escaped = false;
            match byte {
                TFEND => FEND,
                TFESC => FESC,
                _ => {
                    self.invalid = true;
                    return None;
                }
            }
        } else if byte == FESC {
            self.escaped = true;
            return None;
        } else {
            byte
        };
        if self.bytes.len() > MAX_FRAME {
            self.invalid = true;
        } else {
            self.bytes.push(byte);
        }
        None
    }
}

fn parse_command(bytes: &[u8]) -> Result<Command> {
    let command = bytes[0];
    if command >> 4 != 0 {
        bail!("Only KISS port 0 is supported (received {command:#04x})");
    }
    if command == 0 {
        if bytes.len() < 2 {
            bail!("Empty KISS data frame");
        }
        return Ok(Command::Data(bytes[1..].to_vec()));
    }
    if bytes.len() != 2 {
        bail!("KISS parameter {command:#04x} must have one byte");
    }
    Ok(match command {
        1 => Command::TxDelay(bytes[1]),
        2 => Command::Persistence(bytes[1]),
        3 if bytes[1] != 0 => Command::Slot(bytes[1]),
        4 => Command::TxTail(bytes[1]),
        5 if bytes[1] <= 1 => Command::FullDuplex(bytes[1] != 0),
        _ => bail!("Unsupported KISS command or invalid parameter: {command:#04x}"),
    })
}

pub fn encode(frame: &[u8]) -> Vec<u8> {
    let mut bytes = vec![FEND, 0];
    for &byte in frame {
        match byte {
            FEND => bytes.extend([FESC, TFEND]),
            FESC => bytes.extend([FESC, TFESC]),
            _ => bytes.push(byte),
        }
    }
    bytes.push(FEND);
    bytes
}

struct Client {
    stream: TcpStream,
    address: SocketAddr,
    parser: Parser,
    output: VecDeque<u8>,
}

pub struct Server {
    listener: TcpListener,
    clients: Vec<Client>,
}

impl Server {
    pub fn bind() -> Result<Self> {
        Self::bind_address("127.0.0.1:8001")
    }

    pub fn bind_address(address: &str) -> Result<Self> {
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            clients: Vec::new(),
        })
    }

    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn broadcast(&mut self, frame: &[u8], messages: &mut Vec<String>) {
        let encoded = encode(frame);
        self.clients.retain_mut(|client| {
            if client.output.len() + encoded.len() > MAX_QUEUED_BYTES {
                messages.push(format!(
                    "KISS {} disconnected: receive backlog full",
                    client.address
                ));
                return false;
            }
            client.output.extend(&encoded);
            true
        });
    }

    pub fn poll(&mut self, commands: &mut Vec<Command>, messages: &mut Vec<String>) -> Result<()> {
        for _ in 0..MAX_CLIENTS {
            match self.listener.accept() {
                Ok((stream, address)) => {
                    if self.clients.len() == MAX_CLIENTS {
                        messages.push(format!("KISS {address} rejected: client limit reached"));
                        continue;
                    }
                    stream.set_nonblocking(true)?;
                    stream.set_nodelay(true)?;
                    messages.push(format!("KISS client connected: {address}"));
                    self.clients.push(Client {
                        stream,
                        address,
                        parser: Parser::default(),
                        output: VecDeque::new(),
                    });
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        self.clients
            .retain_mut(|client| match poll_client(client, commands) {
                Ok(true) => true,
                Ok(false) => {
                    messages.push(format!("KISS client disconnected: {}", client.address));
                    false
                }
                Err(error) => {
                    messages.push(format!("KISS {}: {error:#}", client.address));
                    false
                }
            });
        Ok(())
    }
}

fn poll_client(client: &mut Client, commands: &mut Vec<Command>) -> Result<bool> {
    let mut buffer = [0u8; 4096];
    // Bound per-client work so a busy TCP peer cannot starve the audio processing.
    for _ in 0..4 {
        match client.stream.read(&mut buffer) {
            Ok(0) => return Ok(false),
            Ok(length) => {
                for &byte in &buffer[..length] {
                    if let Some(command) = client.parser.push(byte) {
                        commands.push(command?);
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => return Err(error.into()),
        }
    }
    for _ in 0..4 {
        if client.output.is_empty() {
            break;
        }
        let (front, _) = client.output.as_slices();
        match client.stream.write(front) {
            Ok(0) => bail!("KISS socket write returned zero"),
            Ok(length) => {
                client.output.drain(..length);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn escapes_binary_and_resynchronizes_after_invalid_frames() {
        let data = vec![0xc0, 0xdb, 0, 255, 0x7e];
        let mut parser = Parser::default();
        let mut wire = vec![FEND, 0, FESC, 7, FEND];
        wire.extend(encode(&data));
        let mut results: Vec<_> = wire.into_iter().filter_map(|b| parser.push(b)).collect();
        assert!(results.remove(0).is_err());
        assert_eq!(results.remove(0).unwrap(), Command::Data(data));
        for bytes in [
            vec![FEND, 0x10, 1, FEND],
            vec![FEND, 3, 0, FEND],
            vec![FEND, 5, 2, FEND],
        ] {
            assert!(
                bytes
                    .into_iter()
                    .filter_map(|b| parser.push(b))
                    .next()
                    .unwrap()
                    .is_err()
            );
        }
    }

    #[test]
    fn tcp_receives_commands_and_broadcasts_frames() {
        let mut server = Server::bind_address("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(server.listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let packet = vec![0, 1, 0xc0, 0xdb, 255];
        let wire = encode(&packet);
        // Deliberately split an escaped frame across socket writes.
        client.write_all(&wire[..5]).unwrap();
        let mut commands = Vec::new();
        let mut messages = Vec::new();
        server.poll(&mut commands, &mut messages).unwrap();
        client.write_all(&wire[5..]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while commands.is_empty() && Instant::now() < deadline {
            server.poll(&mut commands, &mut messages).unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(commands, [Command::Data(packet.clone())]);
        server.broadcast(&packet, &mut messages);
        server.poll(&mut commands, &mut messages).unwrap();
        let mut received = vec![0; wire.len()];
        client.read_exact(&mut received).unwrap();
        assert_eq!(received, wire);
    }
}
