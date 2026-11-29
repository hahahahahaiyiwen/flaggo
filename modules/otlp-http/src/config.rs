use std::time::Duration;

pub const DEFAULT_MAXIMUM_DECOMPRESSED_REQUEST_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OtlpReceiverConfig {
    maximum_decompressed_request_bytes: usize,
    pub(crate) expose_inbox_health: bool,
    pub(crate) ingress: Option<IngressLimits>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct IngressLimits {
    pub before_authentication: bool,
    pub maximum_wire_bytes: usize,
    pub request_timeout: Duration,
    pub maximum_concurrent_requests: usize,
}

impl OtlpReceiverConfig {
    pub fn new(maximum_decompressed_request_bytes: usize) -> Result<Self, String> {
        if maximum_decompressed_request_bytes == 0
            || maximum_decompressed_request_bytes == usize::MAX
        {
            return Err(
                "maximum decompressed OTLP request bytes must be between 1 and usize::MAX - 1"
                    .into(),
            );
        }
        Ok(Self {
            maximum_decompressed_request_bytes,
            expose_inbox_health: false,
            ingress: None,
        })
    }

    /// Bound wire bytes, total request time (including append), and authenticated concurrency.
    pub fn with_ingress_limits(
        mut self,
        maximum_wire_bytes: usize,
        request_timeout: Duration,
        maximum_concurrent_requests: usize,
    ) -> Result<Self, String> {
        if maximum_wire_bytes == 0
            || request_timeout.is_zero()
            || std::time::Instant::now()
                .checked_add(request_timeout)
                .is_none()
            || !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&maximum_concurrent_requests)
        {
            return Err("wire bytes and request timeout must be positive, the deadline must be representable, and concurrency must fit a positive semaphore permit count".into());
        }
        self.ingress = Some(IngressLimits {
            before_authentication: false,
            maximum_wire_bytes,
            request_timeout,
            maximum_concurrent_requests,
        });
        Ok(self)
    }

    /// Include in-flight authentication in the same no-wait listener concurrency limit.
    pub fn with_pre_auth_ingress_limits(
        self,
        maximum_wire_bytes: usize,
        request_timeout: Duration,
        maximum_concurrent_requests: usize,
    ) -> Result<Self, String> {
        let mut bounded = self.with_ingress_limits(
            maximum_wire_bytes,
            request_timeout,
            maximum_concurrent_requests,
        )?;
        if let Some(limits) = &mut bounded.ingress {
            limits.before_authentication = true;
        }
        Ok(bounded)
    }

    /// Opt in only at a trusted-local listener; public health must not reveal inventory.
    #[must_use]
    pub fn with_local_health_details(mut self) -> Self {
        self.expose_inbox_health = true;
        self
    }

    #[must_use]
    pub const fn maximum_decompressed_request_bytes(self) -> usize {
        self.maximum_decompressed_request_bytes
    }
}

impl Default for OtlpReceiverConfig {
    fn default() -> Self {
        Self {
            maximum_decompressed_request_bytes: DEFAULT_MAXIMUM_DECOMPRESSED_REQUEST_BYTES,
            expose_inbox_health: false,
            ingress: None,
        }
    }
}
