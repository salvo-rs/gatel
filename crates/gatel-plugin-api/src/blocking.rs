#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub jobs: usize,
    pub memory_bytes: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            jobs: 16,
            memory_bytes: 256 * 1024 * 1024,
        }
    }
}
impl Limits {
    pub fn validate(self) -> Result<Self, &'static str> {
        if !(1..=1024).contains(&self.jobs) || self.memory_bytes == 0 {
            return Err("blocking limits require 1..1024 jobs and nonzero memory bytes");
        }
        Ok(self)
    }
}
