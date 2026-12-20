//! Health check settings for the VPN supervisor
//!
//! [`ReconnectionPolicy`] holds the `[reconnection]` config table: how often
//! the supervisor probes the health check endpoint and how many failed probes
//! in a row start a recovery. Recovery timing itself is fixed in
//! [`crate::vpn::recovery`].

/// Health check configuration read from the `[reconnection]` table
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ReconnectionPolicy {
    /// Number of consecutive health check failures before triggering reconnection
    #[serde(default = "default_consecutive_failures")]
    pub consecutive_failures_threshold: u32,

    /// Health check interval in seconds
    #[serde(default = "default_health_check_interval")]
    pub health_check_interval_secs: u64,

    /// Health check endpoint URL (HTTP/HTTPS)
    pub health_check_endpoint: String,
}

fn default_consecutive_failures() -> u32 {
    1
}
fn default_health_check_interval() -> u64 {
    10
}

impl ReconnectionPolicy {
    /// Validate the entire policy
    ///
    /// Checks all fields against their valid ranges and constraints.
    ///
    /// # Returns
    ///
    /// * `Ok(())` if all fields are valid
    /// * `Err(PolicyValidationError)` with the first validation error encountered
    pub fn validate(&self) -> Result<(), PolicyValidationError> {
        self.validate_consecutive_failures()?;
        self.validate_health_check_interval()?;
        self.validate_health_check_endpoint()?;
        Ok(())
    }

    /// Validate consecutive_failures_threshold is within range 1-10
    fn validate_consecutive_failures(&self) -> Result<(), PolicyValidationError> {
        if self.consecutive_failures_threshold < 1 || self.consecutive_failures_threshold > 10 {
            Err(PolicyValidationError::InvalidConsecutiveFailures(
                self.consecutive_failures_threshold,
            ))
        } else {
            Ok(())
        }
    }

    /// Validate health_check_interval_secs is within range 10-3600
    fn validate_health_check_interval(&self) -> Result<(), PolicyValidationError> {
        if self.health_check_interval_secs < 10 || self.health_check_interval_secs > 3600 {
            Err(PolicyValidationError::InvalidHealthCheckInterval(
                self.health_check_interval_secs,
            ))
        } else {
            Ok(())
        }
    }

    /// Validate health_check_endpoint is a valid HTTP/HTTPS URL
    fn validate_health_check_endpoint(&self) -> Result<(), PolicyValidationError> {
        use url::Url;

        match Url::parse(&self.health_check_endpoint) {
            Ok(url) => match url.scheme() {
                "http" | "https" => Ok(()),
                scheme => Err(PolicyValidationError::InvalidEndpointUrl(format!(
                    "URL scheme must be http or https, got: {}",
                    scheme
                ))),
            },
            Err(e) => Err(PolicyValidationError::InvalidEndpointUrl(format!(
                "Failed to parse URL: {}",
                e
            ))),
        }
    }
}

/// Validation errors for ReconnectionPolicy
#[derive(Debug, thiserror::Error)]
pub enum PolicyValidationError {
    #[error("consecutive_failures_threshold must be between 1 and 10, got: {0}")]
    InvalidConsecutiveFailures(u32),

    #[error("health_check_interval_secs must be between 10 and 3600, got: {0}")]
    InvalidHealthCheckInterval(u64),

    #[error("health_check_endpoint must be a valid HTTP/HTTPS URL: {0}")]
    InvalidEndpointUrl(String),
}
