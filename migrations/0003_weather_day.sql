-- Where the weather of each day was looked up (rounded, never exact), and whether the final archive has been read.
CREATE TABLE weather_day (
    day    date PRIMARY KEY,
    lat    real NOT NULL,
    lon    real NOT NULL,
    final  boolean NOT NULL
);
