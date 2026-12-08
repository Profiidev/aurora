//! Incoming file offers and the transfers list, shared by desktop and mobile

use aurora_core::types::{Transfer, TransferState};
use gpui::{
  Context, Div, InteractiveElement, IntoElement, ParentElement, SharedString, Styled, div,
  prelude::FluentBuilder,
};
use gpui_kit::component::{
  ActiveTheme, Sizable,
  button::{Button, ButtonVariants},
  h_flex,
  progress::Progress,
  v_flex,
};

use crate::{
  app::AppView,
  widgets::{ItemVariant, card, card_content, card_header, item, muted},
};

/// "2.4 MB"
pub(crate) fn size(bytes: u64) -> String {
  match bytes {
    b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
    b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
    b if b >= 1 << 10 => format!("{:.0} KB", b as f64 / 1024.0),
    b => format!("{b} B"),
  }
}

/// "Received from Pixel · 2.4 MB", "Sending to Pixel · 40%"
pub(crate) fn transfer_detail(t: &Transfer) -> SharedString {
  let who = &t.device_name;
  let percent = (t.percent()).map_or_else(|| size(t.done), |p| format!("{p}%"));
  match (&t.state, t.incoming) {
    (TransferState::Offered, _) => format!("From {who} · waiting for you"),
    (TransferState::Waiting, _) => format!("To {who} · waiting for approval"),
    (TransferState::Running, true) => format!("Receiving from {who} · {percent}"),
    (TransferState::Running, false) => format!("Sending to {who} · {percent}"),
    (TransferState::Done, true) => format!("Received from {who} · {}", size(t.done)),
    (TransferState::Done, false) => format!("Sent to {who} · {}", size(t.done)),
    (TransferState::Declined, _) => format!("Declined · {who}"),
    (TransferState::Cancelled, _) => format!("Cancelled · {who}"),
    (TransferState::Failed(e), _) => format!("Failed: {e}"),
  }
  .into()
}

impl AppView {
  /// Asks about the first waiting incoming file, if any
  pub(crate) fn offer_card(&mut self, cx: &mut Context<Self>) -> Option<Div> {
    let t = self.offer()?.clone();
    let id = t.id;
    Some(
      card(cx, true)
        .child(card_header(
          cx,
          true,
          format!("{} wants to send a file", t.device_name),
          Some(match t.size {
            Some(s) => format!("{} · {}", t.name, size(s)).into(),
            None => t.name.clone().into(),
          }),
          None,
        ))
        .child(
          card_content(true).child(
            h_flex()
              .justify_end()
              .gap_2()
              .child(
                Button::new("file-decline")
                  .cursor_pointer()
                  .debug_selector(|| "file-decline".into())
                  .outline()
                  .small()
                  .label("Decline")
                  .on_click(cx.listener(move |this, _, _, cx| this.decide_file(id, false, cx))),
              )
              .child(
                Button::new("file-accept")
                  .cursor_pointer()
                  .debug_selector(|| "file-accept".into())
                  .primary()
                  .small()
                  .label("Accept")
                  .on_click(cx.listener(move |this, _, _, cx| this.decide_file(id, true, cx))),
              ),
          ),
        ),
    )
  }

  /// The newest `limit` transfers, newest first, or a placeholder
  pub(crate) fn transfer_list(&mut self, limit: usize, cx: &mut Context<Self>) -> Div {
    let shown: Vec<Transfer> = self.transfers.iter().rev().take(limit).cloned().collect();
    if shown.is_empty() {
      return v_flex().child(muted(cx, "Nothing sent or received yet"));
    }
    v_flex().gap_2().children(shown.into_iter().map(|t| {
      let id = t.id;
      let cancel = (!t.state.is_over()).then(|| {
        Button::new(SharedString::from(format!("cancel-{id}")))
          .cursor_pointer()
          .ghost()
          .xsmall()
          .label("Cancel")
          .on_click(cx.listener(move |this, _, _, cx| this.cancel_file(id, cx)))
          .into_any_element()
      });
      v_flex()
        .gap_1()
        .child(item(
          cx,
          ItemVariant::Muted,
          true,
          None,
          t.name.clone(),
          Some(transfer_detail(&t)),
          cancel,
        ))
        .when_some(
          t.percent().filter(|_| t.state == TransferState::Running),
          |c, p| {
            c.child(
              div().px_1().child(
                Progress::new(SharedString::from(format!("progress-{id}")))
                  .value(p as f32)
                  .color(cx.theme().primary),
              ),
            )
          },
        )
    }))
  }
}

#[cfg(test)]
mod tests {
  use aurora_core::types::{Event, TransferState};
  use gpui::{AppContext, TestAppContext};

  use super::*;
  use crate::{Platform, test_support::*};

  #[gpui::test]
  fn offers_are_answered_on_any_platform(cx: &mut TestAppContext) {
    for (platform, accept, button) in [
      (Platform::Desktop, true, "file-accept"),
      (Platform::Mobile, false, "file-decline"),
    ] {
      let fake = FakeBackend::new(vec![device("a", "home")]);
      fake.set(|s| s.transfers = vec![transfer(7, true, TransferState::Offered)]);
      let (_, vcx) = open_app(cx, platform, fake.clone());
      click(vcx, button);
      assert!(fake.calls().contains(&format!("decide_file 7 {accept}")));
    }
  }

  #[gpui::test]
  fn progress_updates_in_place(cx: &mut TestAppContext) {
    let fake = FakeBackend::new(vec![device("a", "home")]);
    let (app, vcx) = open_app(cx, Platform::Desktop, fake.clone());
    let calls = fake.calls().len();
    for done in [10, 20] {
      let t = Transfer {
        done,
        ..transfer(3, false, TransferState::Running)
      };
      vcx.update_entity(&app, |a, cx| a.on_event(Event::Transfer(t), cx));
    }
    draw(vcx);
    vcx.read_entity(&app, |a, _| {
      assert_eq!(a.transfers.len(), 1);
      assert_eq!(a.transfers[0].done, 20);
    });
    assert_eq!(fake.calls().len(), calls, "no backend round trip");
  }

  #[gpui::test]
  fn send_file_needs_a_device_that_takes_files(cx: &mut TestAppContext) {
    let mut d = device("a", "home");
    d.services.retain(|s| s != "files");
    let fake = FakeBackend::new(vec![d]);
    let (app, vcx) = open_app(cx, Platform::Desktop, fake.clone());
    vcx.read_entity(&app, |a, _| assert!(!a.can_send_file()));
    fake.set(|s| s.devices[0].services.push("files".into()));
    vcx.update_entity(&app, |a, cx| a.refresh(cx));
    draw(vcx);
    vcx.read_entity(&app, |a, _| assert!(a.can_send_file()));
    assert!(shown(vcx, "send-file"));
  }

  #[gpui::test]
  fn auto_accept_reaches_the_backend(cx: &mut TestAppContext) {
    let fake = FakeBackend::new(vec![device("a", "home")]);
    let (app, vcx) = open_app(cx, Platform::Mobile, fake.clone());
    vcx.update_entity(&app, |a, cx| a.set_files_auto_accept(true, cx));
    vcx.run_until_parked();
    assert!(
      fake
        .calls()
        .contains(&"set_files_auto_accept true".to_string())
    );
  }

  #[test]
  fn details_read_naturally() {
    let t = transfer(1, true, TransferState::Running);
    assert_eq!(transfer_detail(&t), "Receiving from home · 50%");
    let t = transfer(1, false, TransferState::Done);
    assert_eq!(transfer_detail(&t), "Sent to home · 1 KB");
    let t = Transfer {
      size: None,
      ..transfer(1, true, TransferState::Running)
    };
    assert_eq!(transfer_detail(&t), "Receiving from home · 1 KB");
    assert_eq!(size(5 << 20), "5.0 MB");
  }
}
