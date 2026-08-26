//! Rate Limit service
//!
//! Per-IP rate limiting for the RPC server.
//!
//! Each IP address has two budgets:
//!
//! - size: the server debits the size of each response, in bytes,
//! - time: the server debits the processing time of each request.
//!
//! Each budget earns a fixed income per second, up to a maximum. While a budget is below
//! zero, the server rejects requests from that IP address with `429 Too Many Requests`.
//! A rejected request costs nothing.
//!
//! The server debits a request when it ends or is cancelled, because only then does it
//! know the cost. So one request, or several at once, can put a budget below zero.
//!
//! A streamed response, such as a JSON-RPC batch, is debited after each frame.
//!
//! [`crate::rpc::server`] does not rate limit loopback or excluded addresses.

use std::{
    collections::HashMap,
    future::Future,
    net::IpAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    task::{ready, Context, Poll},
};

use axum::body::Body;
use hyper::{
    body::{Body as HttpBody, Bytes, Frame},
    header::RETRY_AFTER,
    Request, Response, StatusCode,
};
use pin_project_lite::pin_project;
use tokio::time::Instant;
use tower::{Layer, Service};
use tracing::debug;

use cuprate_helper::cast::usize_to_u64;

/// Nanoseconds since [`RateLimitConfig::epoch`].
type Timestamp = u64;
type AtomicTimestamp = AtomicU64;

const NANOS_PER_SEC: u64 = 1_000_000_000;
const NANOS_PER_MILLI: u64 = 1_000_000;

/// The income and maximum of a budget.
#[derive(Copy, Clone, Debug)]
struct Limit {
    /// The bytes or nanoseconds that the budget earns each second.
    income: u64,
    /// The time in nanoseconds that the income needs to fill the budget from zero.
    /// This field stores the maximum.
    time_to_fill: u64,
}

impl Limit {
    /// Create the limit of a budget. Returns `None` if `max` or `income` is `0`.
    fn new(max: u64, income: u64) -> Option<Self> {
        (max != 0 && income != 0).then(|| Self {
            income,
            time_to_fill: Self::time_to_earn(max, income),
        })
    }

    /// The time in nanoseconds that `income` per second needs to earn `amount`. Rounds up
    /// and saturates.
    fn time_to_earn(amount: u64, income: u64) -> u64 {
        let nanos = (u128::from(amount) * u128::from(NANOS_PER_SEC)).div_ceil(u128::from(income));
        u64::try_from(nanos).unwrap_or(u64::MAX)
    }
}

/// A budget that earns a fixed income per second, up to a maximum.
///
/// It stores `full_at`, the time when it is full again, instead of an amount. At `now` it is:
///
/// - full if `full_at <= now`,
/// - zero or more if `full_at - now <= time_to_fill`,
/// - below zero if `full_at - now > time_to_fill`.
///
/// A debit moves `full_at` later. The default, `0`, is full. This is akin to the generic
/// cell rate algorithm.
///
/// For example, with a 10 MB maximum and 1 MB/s income, a 12 MB debit from full sets
/// `full_at` to `now + 12 s`. The budget is at -2 MB, so the server rejects requests for 2 s.
#[derive(Default)]
struct Budget {
    full_at: AtomicTimestamp,
}

impl Budget {
    /// Whether the budget is full at `now`.
    fn is_full(&self, now: Timestamp) -> bool {
        self.full_at.load(Ordering::Relaxed) <= now
    }

    /// The [`Timestamp`] from which the budget is zero or more, until the next debit.
    fn admit_at(&self, limit: Limit) -> Timestamp {
        self.full_at
            .load(Ordering::Relaxed)
            .saturating_sub(limit.time_to_fill)
    }

    /// Move `full_at` later by the time that the income needs to earn `amount`.
    fn debit(&self, limit: Limit, amount: u64, now: Timestamp) {
        let time_to_earn_back = Limit::time_to_earn(amount, limit.income);

        self.full_at
            .update(Ordering::Relaxed, Ordering::Relaxed, |full_at| {
                // A budget stops at its maximum, so a `full_at` in the past means full now.
                full_at.max(now).saturating_add(time_to_earn_back)
            });
    }
}

/// The size and time budgets of an IP address.
#[derive(Default)]
struct IpBudgets {
    size: Budget,
    time: Budget,
}

impl IpBudgets {
    /// When the server accepts requests from this IP address again.
    fn admit_at(&self, config: &RateLimitConfig) -> Timestamp {
        // A disabled budget never delays a request.
        let size_admit_at = config
            .size_budget_limit
            .map_or(0, |limit| self.size.admit_at(limit));
        let time_admit_at = config
            .time_budget_limit
            .map_or(0, |limit| self.time.admit_at(limit));
        size_admit_at.max(time_admit_at)
    }
}

/// The limits of the per-IP budgets, and their clock.
#[derive(Copy, Clone, Debug)]
pub(super) struct RateLimitConfig {
    /// The limit of the size budget, in bytes. `None` if disabled.
    size_budget_limit: Option<Limit>,
    /// The limit of the time budget, in nanoseconds. `None` if disabled.
    time_budget_limit: Option<Limit>,
    /// [`Timestamp`]s count from this instant.
    epoch: Instant,
}

impl RateLimitConfig {
    /// Create a `RateLimitConfig` from the RPC configuration. Sizes are in bytes, times in
    /// milliseconds and incomes per second. A `0` maximum or income disables a budget.
    /// Returns `None` if both budgets are disabled.
    pub(super) fn new(
        max_budget_size: u64,
        income_size: u64,
        max_budget_time: u64,
        income_time: u64,
    ) -> Option<Self> {
        let size_budget_limit = Limit::new(max_budget_size, income_size);
        let time_budget_limit = Limit::new(
            max_budget_time.saturating_mul(NANOS_PER_MILLI),
            income_time.saturating_mul(NANOS_PER_MILLI),
        );

        (size_budget_limit.is_some() || time_budget_limit.is_some()).then(|| Self {
            size_budget_limit,
            time_budget_limit,
            epoch: Instant::now(),
        })
    }

    /// The current [`Timestamp`].
    fn now(&self) -> Timestamp {
        u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

/// The budgets of each IP address that uses an RPC server.
pub(super) struct RpcRateLimitCache {
    per_ip_budgets: HashMap<IpAddr, Arc<IpBudgets>>,
    config: RateLimitConfig,
}

impl RpcRateLimitCache {
    /// Create an empty `RpcRateLimitCache`.
    pub(super) fn new(config: RateLimitConfig) -> Self {
        Self {
            per_ip_budgets: HashMap::new(),
            config,
        }
    }

    /// Create the rate limit layer for a connection from `ip`.
    pub(super) fn layer(&mut self, ip: IpAddr) -> RateLimitLayer {
        RateLimitLayer {
            config: self.config,
            budgets: Arc::clone(self.per_ip_budgets.entry(ip).or_default()),
            ip,
        }
    }

    /// Remove the budgets that are full and not in use. This loses no data, because an
    /// unknown IP address also gets a full budget.
    pub(super) fn sweep(&mut self) {
        let now = self.config.now();

        self.per_ip_budgets.retain(|_, ip_budgets| {
            // `get_mut` succeeds only if no connection or request holds these budgets.
            let unused_and_full = Arc::get_mut(ip_budgets)
                .is_some_and(|budgets| budgets.size.is_full(now) && budgets.time.is_full(now));
            !unused_and_full
        });
    }
}

/// A [`Layer`] that applies [`RateLimit`] to a connection.
#[derive(Clone)]
pub(super) struct RateLimitLayer {
    config: RateLimitConfig,
    budgets: Arc<IpBudgets>,
    ip: IpAddr,
}

impl RateLimitLayer {
    /// Whether a budget of the IP address is below zero.
    pub(super) fn is_over_limit(&self) -> bool {
        self.config.now() < self.budgets.admit_at(&self.config)
    }
}

impl<S> Layer<S> for RateLimitLayer {
    type Service = RateLimit<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RateLimit {
            inner,
            config: self.config,
            budgets: Arc::clone(&self.budgets),
            ip: self.ip,
        }
    }
}

/// Applies the budgets of an IP address to its requests. Rejects a request
/// with `429 Too Many Requests` if a budget is below zero.
#[derive(Clone)]
pub(super) struct RateLimit<S> {
    inner: S,
    config: RateLimitConfig,
    budgets: Arc<IpBudgets>,
    ip: IpAddr,
}

impl<S, B> Service<Request<B>> for RateLimit<S>
where
    S: Service<Request<B>, Response = Response<Body>>,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = ResponseFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        let now = self.config.now();
        let admit_at = self.budgets.admit_at(&self.config);

        if now < admit_at {
            let retry_after_secs = (admit_at - now).div_ceil(NANOS_PER_SEC);
            debug!(
                "RPC rate limited IP address {}, retry after {retry_after_secs} s",
                self.ip
            );
            return ResponseFuture::RateLimited { retry_after_secs };
        }

        ResponseFuture::Admitted {
            future: self.inner.call(request),
            debit: DebitGuard {
                config: self.config,
                budgets: Arc::clone(&self.budgets),
                started_at: now,
                response_size: 0,
            },
        }
    }
}

pin_project! {
    /// The response future of [`RateLimit`].
    #[project = ResponseFutureProj]
    pub(super) enum ResponseFuture<F> {
        /// The request is rate limited. Send `429 Too Many Requests`.
        RateLimited { retry_after_secs: u64 },
        /// The server processes the request.
        Admitted {
            #[pin]
            future: F,
            debit: DebitGuard,
        },
    }
}

impl<F, E> Future for ResponseFuture<F>
where
    F: Future<Output = Result<Response<Body>, E>>,
{
    type Output = Result<Response<Body>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project() {
            ResponseFutureProj::RateLimited { retry_after_secs } => {
                let response = Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header(RETRY_AFTER, *retry_after_secs)
                    .body(Body::empty())
                    .expect("valid response builder");

                Poll::Ready(Ok(response))
            }
            ResponseFutureProj::Admitted { future, debit } => {
                let response = ready!(future.poll(cx))?;

                let Some(size) = response.body().size_hint().exact() else {
                    return Poll::Ready(Ok(response.map(|body| {
                        Body::new(StreamedBody {
                            body,
                            config: debit.config,
                            budgets: Arc::clone(&debit.budgets),
                            debit: None,
                        })
                    })));
                };
                debit.response_size = size;

                Poll::Ready(Ok(response))
            }
        }
    }
}

/// A response body whose size is not known up front. Each frame is debited like a request.
struct StreamedBody {
    body: Body,
    config: RateLimitConfig,
    budgets: Arc<IpBudgets>,
    /// Debits the frame in progress. `None` between frames.
    debit: Option<DebitGuard>,
}

impl HttpBody for StreamedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();

        let debit = this.debit.get_or_insert_with(|| DebitGuard {
            config: this.config,
            budgets: Arc::clone(&this.budgets),
            started_at: this.config.now(),
            response_size: 0,
        });

        let frame = ready!(Pin::new(&mut this.body).poll_frame(cx));

        if let Some(Ok(frame)) = &frame {
            debit.response_size = frame.data_ref().map_or(0, |data| usize_to_u64(data.len()));
        }
        this.debit = None;

        Poll::Ready(frame)
    }
}

/// Debits the response size and processing time of a request, or of a frame of a streamed
/// response, on drop, so a cancelled request still pays for its processing time.
pub(super) struct DebitGuard {
    config: RateLimitConfig,
    budgets: Arc<IpBudgets>,
    started_at: Timestamp,
    /// `0` until the response is ready.
    response_size: u64,
}

impl Drop for DebitGuard {
    fn drop(&mut self) {
        let now = self.config.now();

        if let Some(limit) = self.config.size_budget_limit {
            self.budgets.size.debit(limit, self.response_size, now);
        }
        if let Some(limit) = self.config.time_budget_limit {
            let processing_time = now.saturating_sub(self.started_at);
            self.budgets.time.debit(limit, processing_time, now);
        }
    }
}
