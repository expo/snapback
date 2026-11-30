use snapback6_core::wire::Edit;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum Faults {
    #[default]
    None,
    DecideGap,
    ExecuteTwice,
    SkipOutcomeCollection,
    ForgetCollectedVerdict,
    ReadFrontierBeforeDeciding,
    SkipRetainedChain,
    AdoptIncarnation,
    IgnorePeer,
    SkipDigest,
    TruncateNoteId,
    ExclusiveTitleLimit,
    SortByWriteId,
    InvertReplay,
    ConflictAccepted,
    RefuseSameWrite,
    ExecuteSameWrite,
    HistoricalRow,
    SparseCuts,
    ExtraImages,
    ExtraOutcome,
    SkipUnchangedWrite,
    IgnoreRecordedProof,
    FutureAck,
    OtherInvalidId,
    ReevaluateBodyRefusal,
    OverwriteVerdict,
    SecondaryNumberOne,
    SecondaryZeroBase,
    RejectFullRequest,
    RestartLosesDecisions,
    RowReasonFirst,
    IrregularCuts,
    StaleCut,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum Turn {
    Complete,
    BeforeAcknowledgement,
    AfterAcknowledgement,
    BetweenDecisions(u8),
    AfterDecision,
    OtherBeforeSnapshot(Edit),
    AfterSnapshot,
    BeforeExposure,
}
