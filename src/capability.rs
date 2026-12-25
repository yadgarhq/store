//! What an engine can do, and what a module needs it to do.
//!
//! D7's consequence: "any database" means "any database with the required
//! capabilities". The module declares, [`crate::probe`] establishes, and a gap
//! is a boot failure — never a silent degradation. A module that quietly loses
//! vector search returns worse answers instead of an error, and nothing
//! surfaces it.
//!
//! "Establishes" rather than "probes", because D69 splits the two and the
//! difference is load-bearing. A capability is either PROBED — an expression the
//! engine evaluates or rejects — or ASSERTED from engine identity where no query
//! can reveal it. Full-text scoring is the second kind: MariaDB publishes no
//! algorithm and no runtime flag exposes one, so the only honest answer carries
//! the version it was concluded from and a citation. Letting an assertion pass
//! as a measurement is the failure this split exists to prevent.

use std::collections::{BTreeMap, BTreeSet};

/// A capability a module may require of its engine.
///
/// Deliberately coarse and domain-shaped rather than a feature matrix. The
/// question is "can this module run here", not "which SQL dialect is this".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Capability {
    /// Multi-statement transactions with rollback. Required by every module:
    /// D5 makes one `-db` call one business operation and one transaction.
    Transactions,
    /// Vector similarity search. Required by the ranked modules only — memory,
    /// wiki, graph. The addressed modules must not require it (D10).
    ///
    /// Deliberately COARSE, and that is a decision rather than an oversight
    /// (D69): it separates neither exact from approximate search nor one
    /// distance metric from another, because no module's contract currently
    /// turns on either. It splits the day one does — which is what makes
    /// `#[non_exhaustive]` load-bearing here, since a split is a compile error
    /// at every call site, and that is the correct blast radius.
    Vector,
    /// Full-text search scored with **BM25**, which is what `recall/v1`
    /// declares.
    ///
    /// Named at the granularity the MODULE requires rather than the one the
    /// engine advertises (D69), and MariaDB is why. InnoDB has full-text search,
    /// so a boolean `FullText` would pass — while it scores with a TF-IDF
    /// variant, and the module would return worse answers having satisfied its
    /// own check. A boolean model cannot express "present but wrong"; naming it
    /// precisely can.
    FullTextBm25,
    /// Server-side JSON storage and querying.
    Json,
    /// `SELECT ... FOR UPDATE` or equivalent. Not needed for D8's optimistic
    /// compare-and-set, but a module doing queue-like work may want it.
    RowLocking,
}

impl Capability {
    /// The name used in error messages. Lowercase and stable — it is what an
    /// operator greps for.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transactions => "transactions",
            Self::Vector => "vector",
            Self::FullTextBm25 => "fulltext-bm25",
            Self::Json => "json",
            Self::RowLocking => "row-locking",
        }
    }
}

impl std::fmt::Display for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A set of capabilities — either what an engine offers or what a module needs.
///
/// Ordered, so a missing-capability error lists gaps deterministically. An
/// error message that changes order between runs is one nobody can diff.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilitySet(BTreeSet<Capability>);

impl<const N: usize> From<[Capability; N]> for CapabilitySet {
    fn from(caps: [Capability; N]) -> Self {
        Self(caps.into_iter().collect())
    }
}

impl FromIterator<Capability> for CapabilitySet {
    fn from_iter<I: IntoIterator<Item = Capability>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl CapabilitySet {
    pub fn contains(&self, cap: Capability) -> bool {
        self.0.contains(&cap)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = Capability> + '_ {
        self.0.iter().copied()
    }

    /// Check this engine's capabilities against what a module requires.
    ///
    /// Reports **every** gap, not the first. One at a time turns a boot failure
    /// into a guessing game: fix one, redeploy, discover the next.
    pub fn satisfies(&self, required: &CapabilitySet) -> Result<(), CapabilityError> {
        let missing: Vec<Capability> = required.iter().filter(|cap| !self.contains(*cap)).collect();

        if missing.is_empty() {
            Ok(())
        } else {
            Err(CapabilityError::Missing(missing))
        }
    }
}

/// HOW a capability was established (D69).
///
/// Recorded per capability, and never collapsed to a bare boolean, because an
/// operator reading a boot failure must be able to tell a measurement from a
/// belief. The two carry different weight and age differently: a probe is true
/// of the engine in front of you, an assertion is true of what was documented
/// about a version on the day someone wrote it down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Determination {
    /// An expression the engine evaluated or rejected. Authoritative.
    Probed,

    /// Concluded from engine identity, because no query reveals it.
    ///
    /// A deliberate, bounded re-entry of the version table D69's first rule
    /// otherwise rejects — permitted ONLY where no probe exists, and required to
    /// carry its own provenance so the boundary stays visible. The citation is
    /// DATA rather than a comment: when the upstream ticket ships, the table
    /// changes in one place and the assertion flips, instead of the fix
    /// depending on someone grepping for a comment.
    Asserted {
        /// The version string actually observed, e.g. "11.8.8-MariaDB-ubu2404".
        observed_version: String,
        /// What was concluded, in one line.
        conclusion: String,
        /// Where the conclusion comes from — a ticket, a spec, a release note.
        source: String,
    },
}

impl std::fmt::Display for Determination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Probed => f.write_str("probed"),
            Self::Asserted {
                observed_version,
                source,
                ..
            } => write!(f, "asserted from {observed_version}, {source}"),
        }
    }
}

/// What one engine offers, and how each answer was reached.
///
/// `satisfies` stays set-based so the arithmetic is unchanged; the report adds
/// provenance to the ERROR, which is the text an operator reads at boot.
/// "missing fulltext-bm25 (asserted from 11.8.8-MariaDB, MDEV-36568)" is worth
/// strictly more than "missing fulltext-bm25", and costs one line to carry.
#[derive(Debug, Clone, Default)]
pub struct CapabilityReport {
    offered: BTreeMap<Capability, Determination>,
    absent: BTreeMap<Capability, Determination>,
    /// What the operator should read beside a determination, keyed like the
    /// two maps above. Written only by [`Self::record_with_message`], and
    /// cleared by every record, so a message never outlives the write it
    /// explains.
    messages: BTreeMap<Capability, String>,
}

impl CapabilityReport {
    /// Record one determination. **The LATER call wins**, and a capability
    /// recorded present and then absent ends up absent.
    ///
    /// Last-write-wins rather than a hard error on a conflicting re-record,
    /// because [`crate::probe`] documents a two-pass flow — function probes
    /// before migrations, index-dependent probes after — that accumulates both
    /// passes into ONE report through this method. Refusing the second write
    /// would make that flow impossible without a merge API this crate does not
    /// have, so the ordering is the contract instead: the passes run in a stated
    /// order, and the last one to look is the one that saw the finished engine.
    ///
    /// Removing from the opposite map is the load-bearing half. Leaving a stale
    /// entry in `offered` made [`Self::offers`] answer true for a capability the
    /// second pass had just found missing, so `satisfies` returned `Ok` and the
    /// module booted against an engine that cannot serve it — exactly the silent
    /// degradation D7 refuses. A stale entry in `absent` is quieter but the same
    /// class: [`Self::determination`] would report the superseded provenance in
    /// the boot error, and provenance is what D69 is for.
    pub fn record(&mut self, cap: Capability, present: bool, how: Determination) {
        self.messages.remove(&cap);
        if present {
            self.absent.remove(&cap);
            self.offered.insert(cap, how);
        } else {
            self.offered.remove(&cap);
            self.absent.insert(cap, how);
        }
    }

    /// [`Self::record`], plus a message an operator can act on.
    ///
    /// Added for the PostgreSQL probe (memory M10), where an absence has a
    /// remedy the determination alone cannot name: "fulltext-bm25 (probed)"
    /// says what is missing, and "the `pg_textsearch` extension is not created
    /// in this database" says what to create. The message is DATA, carried into
    /// [`CapabilityError::MissingWithProvenance`], for the reason the
    /// assertion's citation is.
    ///
    /// Same ordering contract as [`Self::record`]: the later call wins, and its
    /// message replaces, or a plain `record` clears, the earlier one.
    pub fn record_with_message(
        &mut self,
        cap: Capability,
        present: bool,
        how: Determination,
        message: impl Into<String>,
    ) {
        self.record(cap, present, how);
        self.messages.insert(cap, message.into());
    }

    /// The message recorded with this capability's latest determination, if
    /// that record carried one.
    pub fn message(&self, cap: Capability) -> Option<&str> {
        self.messages.get(&cap).map(String::as_str)
    }

    pub fn offers(&self, cap: Capability) -> bool {
        self.offered.contains_key(&cap)
    }

    /// How this capability was established, present or not.
    pub fn determination(&self, cap: Capability) -> Option<&Determination> {
        self.offered.get(&cap).or_else(|| self.absent.get(&cap))
    }

    pub fn offered(&self) -> CapabilitySet {
        self.offered.keys().copied().collect()
    }

    /// What this engine was found to LACK.
    ///
    /// The mirror of [`Self::offered`], and it exists because without it half of
    /// [`Self::record`] had no observer. `record` removes from the opposite map
    /// on every write, and on a PRESENT write nothing could see whether the
    /// `absent` removal happened: [`Self::determination`] consults `offered`
    /// first, so a superseded entry left in `absent` is invisible to it, and
    /// [`Self::offers`] never reads that map at all. Deleting the removal left
    /// every test in this crate green.
    ///
    /// What a stale entry then costs is the thing D69 is for. The provenance a
    /// boot failure prints comes from [`Self::determination`], so a capability
    /// the second pass established as PRESENT would still carry the first pass's
    /// "absent" reasoning the moment `offered` stopped answering — a documented
    /// belief presented as this engine's current state.
    pub fn absent(&self) -> CapabilitySet {
        self.absent.keys().copied().collect()
    }

    /// Check against what a module requires, reporting **every** gap with the
    /// provenance of each.
    pub fn satisfies(&self, required: &CapabilitySet) -> Result<(), CapabilityError> {
        let missing: Vec<Gap> = required
            .iter()
            .filter(|cap| !self.offers(*cap))
            .map(|cap| Gap {
                capability: cap,
                determination: self.determination(cap).cloned(),
                message: self.message(cap).map(str::to_string),
            })
            .collect();

        if missing.is_empty() {
            Ok(())
        } else {
            Err(CapabilityError::MissingWithProvenance(missing))
        }
    }
}

/// One capability a module requires and the engine lacks, with what is known
/// about why.
///
/// A struct rather than the `(Capability, Option<Determination>)` pair it
/// replaces, because M10 added a third thing to carry and a positional triple
/// is a place to swap two fields silently.
///
/// `#[non_exhaustive]`, so a fourth field is not another breaking change. A
/// caller reads the fields; only this crate builds one.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Gap {
    pub capability: Capability,
    /// How the absence was established; `None` when nothing recorded it.
    pub determination: Option<Determination>,
    /// What the operator should do about it, when the record said
    /// ([`CapabilityReport::record_with_message`]).
    pub message: Option<String>,
}

impl std::fmt::Display for Gap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.determination, &self.message) {
            (Some(d), Some(m)) => write!(f, "{} ({d}: {m})", self.capability),
            (Some(d), None) => write!(f, "{} ({d})", self.capability),
            (None, Some(m)) => write!(f, "{} (not established: {m})", self.capability),
            (None, None) => write!(f, "{} (not established)", self.capability),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CapabilityError {
    #[error(
        "engine is missing required capabilities: {}. \
         This is a boot failure by design (D7): a module that silently loses a \
         capability degrades its answers instead of failing.",
        .0.iter().copied().map(Capability::as_str).collect::<Vec<_>>().join(", ")
    )]
    Missing(Vec<Capability>),

    #[error(
        "engine is missing required capabilities: {}. \
         This is a boot failure by design (D7): a module that silently loses a \
         capability degrades its answers instead of failing. Each gap names how \
         it was established (D69) — an asserted gap is a documented belief about \
         a version, not something this engine was asked.",
        .0.iter().map(Gap::to_string).collect::<Vec<_>>().join(", ")
    )]
    MissingWithProvenance(Vec<Gap>),
}
