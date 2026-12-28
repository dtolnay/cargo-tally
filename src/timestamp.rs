use chrono::{NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use std::fmt::{self, Debug, Display};

#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct DateTime(chrono::DateTime<Utc>);

impl DateTime {
    pub fn new(date: NaiveDate, time: NaiveTime) -> Self {
        DateTime(Utc.from_utc_datetime(&NaiveDateTime::new(date, time)))
    }

    pub fn now() -> Self {
        DateTime(Utc::now())
    }

    pub fn seconds(&self) -> i64 {
        self.0.timestamp()
    }

    pub fn millis(&self) -> i64 {
        self.0.timestamp_millis()
    }

    pub fn subsec_nanos(&self) -> u32 {
        self.0.timestamp_subsec_nanos()
    }

    pub fn minimum() -> Self {
        Self::from_timestamp(0, 0)
    }

    pub fn from_timestamp(secs: i64, nanos: u32) -> Self {
        DateTime(chrono::DateTime::from_timestamp(secs, nanos).unwrap())
    }
}

impl From<chrono::DateTime<Utc>> for DateTime {
    fn from(date_time: chrono::DateTime<Utc>) -> Self {
        DateTime(date_time)
    }
}

impl Default for DateTime {
    fn default() -> Self {
        Self::minimum()
    }
}

impl Display for DateTime {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        Display::fmt(&self.0, formatter)
    }
}

impl Debug for DateTime {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        Debug::fmt(&self.0, formatter)
    }
}
