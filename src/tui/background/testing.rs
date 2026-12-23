use super::*;

pub(in crate::tui) struct Console {
    socket: UnixStream,
    path: PathBuf,
}

impl Console {
    pub fn start(
        dir: &Path,
        app: App,
        worker: WorkerHandle,
    ) -> (Self, impl Future<Output = Result<()>> + use<>) {
        let path = dir.join("test.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (socket, peer) = UnixStream::pair().unwrap();
        let server = owner::serve(listener, peer, (80, 24), app, worker);
        (Self { socket, path }, server)
    }

    async fn read(&mut self) -> Reply {
        receive(&mut self.socket, MAX_FRAME).await.unwrap()
    }

    pub async fn expect(&mut self, text: &str) {
        loop {
            let Reply::Draw(data) = self.read().await else {
                panic!("expected a frame with {text}")
            };
            if data.contains(text) {
                break;
            }
        }
    }

    pub async fn key(&mut self, c: char) {
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        send(&mut self.socket, &Event::Key(key)).await.unwrap();
    }

    pub async fn detach(&mut self) {
        self.key('B').await;
        loop {
            match self.read().await {
                Reply::Draw(_) => continue,
                Reply::Detached => break,
                other => panic!("unexpected reply {other:?}"),
            }
        }
    }

    pub async fn check_busy(&self) {
        let mut other = UnixStream::connect(&self.path).await.unwrap();
        let reply: Reply = receive(&mut other, MAX_FRAME).await.unwrap();
        assert!(matches!(reply, Reply::Error(e) if e.contains("другом терминале")));
    }

    async fn reconnect(&mut self, version: u16, width: u16) {
        self.socket = UnixStream::connect(&self.path).await.unwrap();
        assert!(matches!(self.read().await, Reply::Ready(VERSION)));
        let open = Open {
            version,
            width,
            height: 12,
            config: Config::default(),
        };
        send(&mut self.socket, &open).await.unwrap();
    }

    pub async fn check_reconnect(&mut self) {
        self.reconnect(VERSION + 1, 40).await;
        assert!(receive::<Reply>(&mut self.socket, MAX_FRAME).await.is_err());
        self.reconnect(VERSION, u16::MAX).await;
        assert!(receive::<Reply>(&mut self.socket, MAX_FRAME).await.is_err());
        self.reconnect(VERSION, 40).await;
    }
}
