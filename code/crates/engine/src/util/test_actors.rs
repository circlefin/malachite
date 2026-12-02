//! Stand-in actors for unit tests.

use std::marker::PhantomData;

use async_trait::async_trait;
use ractor::{Actor, ActorProcessingErr, ActorRef};

/// Accepts and drops every message.
pub struct IgnoreActor<Msg> {
    _marker: PhantomData<fn(Msg)>,
}

#[async_trait]
impl<Msg> Actor for IgnoreActor<Msg>
where
    Msg: ractor::Message,
{
    type Msg = Msg;
    type State = ();
    type Arguments = ();

    async fn pre_start(&self, _myself: ActorRef<Msg>, _args: ()) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Msg>,
        _msg: Msg,
        _state: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        Ok(())
    }
}

pub async fn spawn_ignore_actor<Msg>() -> ActorRef<Msg>
where
    Msg: ractor::Message,
{
    IgnoreActor::<Msg>::spawn(
        None,
        IgnoreActor {
            _marker: PhantomData,
        },
        (),
    )
    .await
    .unwrap()
    .0
}
