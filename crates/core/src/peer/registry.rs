use std::{
  any::{Any, TypeId},
  collections::HashMap,
  sync::Arc,
};

use anyhow::Result;
use aurora_proto::{decode, encode};

use super::{Framed, PeerCtx, PeerDatagram, PeerMessage, PeerRequest, PeerStream, Pipe, Service};
use crate::{ipc::command::BoxFuture, services::Core};

type NotifyFn = Arc<dyn Fn(Vec<u8>, PeerCtx) -> BoxFuture<Result<()>> + Send + Sync>;
type RequestFn = Arc<dyn Fn(Vec<u8>, PeerCtx) -> BoxFuture<Result<Vec<u8>>> + Send + Sync>;
type StreamFn = Arc<dyn Fn(Vec<u8>, PeerCtx, Pipe) -> BoxFuture<Result<()>> + Send + Sync>;
type DatagramFn = Arc<dyn Fn(&[u8], &PeerCtx) -> Result<()> + Send + Sync>;

#[derive(Clone)]
enum Handler {
  Notify(NotifyFn),
  Request(RequestFn),
  Stream(StreamFn, i32),
}

/// A service's connection hooks, type-erased
trait Hooks: Send + Sync {
  fn connected(&self, ctx: PeerCtx) -> BoxFuture<Result<()>>;
  fn disconnected(&self, device: &str);
}

impl<S: Service> Hooks for Arc<S> {
  fn connected(&self, ctx: PeerCtx) -> BoxFuture<Result<()>> {
    Box::pin(self.clone().connected(ctx))
  }

  fn disconnected(&self, device: &str) {
    S::disconnected(self, device);
  }
}

/// The services one engine runs, with the kinds they receive. [`Core`]
/// (ping, unpair) is always part of it.
pub struct Services {
  states: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
  hooks: Vec<(&'static str, Arc<dyn Hooks>)>,
  handlers: HashMap<&'static str, (&'static str, Handler)>,
  datagrams: HashMap<u16, (&'static str, DatagramFn)>,
}

impl Default for Services {
  fn default() -> Self {
    Self {
      states: HashMap::new(),
      hooks: Vec::new(),
      handlers: HashMap::new(),
      datagrams: HashMap::new(),
    }
    .with(Core)
  }
}

impl Services {
  pub fn new() -> Self {
    Self::default()
  }

  /// Runs `service`; panics when a service or kind is there twice
  pub fn with<S: Service>(mut self, service: S) -> Self {
    let service = Arc::new(service);
    assert!(
      (self.states)
        .insert(TypeId::of::<S>(), service.clone())
        .is_none(),
      "service {} added twice",
      S::NAME
    );
    assert!(
      !self.hooks.iter().any(|(n, _)| *n == S::NAME),
      "two services named {}",
      S::NAME
    );
    self.hooks.push((S::NAME, Arc::new(service.clone())));
    S::register(&mut Registrar {
      service,
      services: &mut self,
    });
    self
  }

  /// Names of the services, as `Hello` announces them
  pub fn names(&self) -> Vec<String> {
    self.hooks.iter().map(|(n, _)| (*n).to_owned()).collect()
  }

  pub(crate) fn get<S: Service>(&self) -> Option<Arc<S>> {
    self.states.get(&TypeId::of::<S>())?.clone().downcast().ok()
  }

  pub(crate) fn connected(&self, ctx: &PeerCtx) -> Vec<(&'static str, BoxFuture<Result<()>>)> {
    (self.hooks.iter())
      .map(|(n, h)| (*n, h.connected(ctx.clone())))
      .collect()
  }

  pub(crate) fn disconnected(&self, device: &str) {
    for (_, h) in &self.hooks {
      h.disconnected(device);
    }
  }

  pub(super) fn notify_handler(&self, kind: &str) -> Option<(&'static str, NotifyFn)> {
    match self.handlers.get(kind)? {
      (s, Handler::Notify(f)) => Some((s, f.clone())),
      _ => None,
    }
  }

  pub(super) fn request_handler(&self, kind: &str) -> Option<(&'static str, RequestFn)> {
    match self.handlers.get(kind)? {
      (s, Handler::Request(f)) => Some((s, f.clone())),
      _ => None,
    }
  }

  pub(super) fn stream_handler(&self, kind: &str) -> Option<(&'static str, StreamFn, i32)> {
    match self.handlers.get(kind)? {
      (s, Handler::Stream(f, p)) => Some((s, f.clone(), *p)),
      _ => None,
    }
  }

  pub(super) fn datagram_handler(&self, id: u16) -> Option<(&'static str, DatagramFn)> {
    let (s, f) = self.datagrams.get(&id)?;
    Some((s, f.clone()))
  }

  fn insert<S: Service>(&mut self, kind: &'static str, handler: Handler) {
    assert!(
      kind
        .strip_prefix(S::NAME)
        .is_some_and(|v| v.starts_with(':')),
      "{kind} must start with \"{}:\"",
      S::NAME
    );
    assert!(
      self.handlers.insert(kind, (S::NAME, handler)).is_none(),
      "peer kind {kind} registered twice"
    );
  }
}

/// Registers the kinds of service `S`, see [`Service::register`]
pub struct Registrar<'a, S> {
  service: Arc<S>,
  services: &'a mut Services,
}

impl<S: Service> Registrar<'_, S> {
  pub fn message<M: PeerMessage<Service = S>>(&mut self) -> &mut Self {
    let s = self.service.clone();
    let f: NotifyFn = Arc::new(move |body, ctx| {
      let s = s.clone();
      Box::pin(async move { M::handle(s, decode(&body)?, ctx).await })
    });
    self.services.insert::<S>(M::KIND, Handler::Notify(f));
    self
  }

  pub fn request<R: PeerRequest<Service = S>>(&mut self) -> &mut Self {
    let s = self.service.clone();
    let f: RequestFn = Arc::new(move |body, ctx| {
      let s = s.clone();
      Box::pin(async move { encode(&R::handle(s, decode(&body)?, ctx).await?) })
    });
    self.services.insert::<S>(R::KIND, Handler::Request(f));
    self
  }

  pub fn stream<T: PeerStream<Service = S>>(&mut self) -> &mut Self {
    let s = self.service.clone();
    let f: StreamFn = Arc::new(move |header, ctx, pipe| {
      let s = s.clone();
      Box::pin(async move { T::handle(s, decode(&header)?, ctx, Framed::new(pipe)).await })
    });
    self
      .services
      .insert::<S>(T::KIND, Handler::Stream(f, T::PRIORITY));
    self
  }

  pub fn datagram<D: PeerDatagram<Service = S>>(&mut self) -> &mut Self {
    let s = self.service.clone();
    let f: DatagramFn = Arc::new(move |body, ctx| D::handle(&s, decode(body)?, ctx));
    assert!(
      (self.services.datagrams)
        .insert(D::ID, (S::NAME, f))
        .is_none(),
      "datagram id {} registered twice",
      D::ID
    );
    self
  }
}
