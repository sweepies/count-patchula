//! The pull request lifecycle, split so decisions are pure and requests
//! stay on the I/O side: [`view`] is the reads the lifecycle made and the
//! admission decisions over them, [`body`] is what the bodies say and the
//! writes that produce them, [`banner`] is the note his section shows
//! while a slow rebuild runs, and [`taint`] is the callout on a PR whose
//! branch someone took from him; [`block`] is how both sit in his section.
pub(crate) mod banner;
mod block;
pub(crate) mod body;
pub(crate) mod taint;
pub(crate) mod view;
