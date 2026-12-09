# An explicit isdst in a zone that keeps one offset moves the time by the zone's daylight saving.
for (tz in c("UTC", "Asia/Tokyo", "Asia/Kolkata", "Etc/GMT-3", "Africa/Lagos")) {
  for (dst in c(-1L, 0L, 1L)) {
    lt <- as.POSIXlt("2020-06-01 12:00:00", tz = tz)
    lt$isdst <- dst
    cat(tz, dst, as.numeric(as.POSIXct(lt)), "\n")
  }
}
lt <- as.POSIXlt("2020-01-15 12:00:00", tz = "America/New_York")
lt$isdst <- 1L
print(as.numeric(as.POSIXct(lt)))

# POSIX rule strings as zones.
for (tz in c("EST5", "JST-9", "<+03>-3", "<-03>3", "EST5EDT", "CET-1CEST,M3.5.0,M10.5.0/3")) {
  x <- as.POSIXct("2020-07-01 12:00:00", tz = tz)
  cat(tz, format(x, "%Y-%m-%d %H:%M:%S %Z %z"), as.numeric(x),
      format(as.POSIXct(1593600000, tz = tz), "%H:%M %Z"), "\n")
}

# Daylight saving past the last transition a zone file lists comes from its rule.
for (tz in c("America/New_York", "Europe/Berlin", "Australia/Sydney", "America/Santiago")) {
  x <- as.POSIXct(c("2099-07-01 12:00:00", "2101-07-01 12:00:00", "2150-01-01 12:00:00",
                    "2400-07-01 12:00", "2101-03-14 02:30"), tz = tz)
  cat(tz, format(x, "%Z %z"), as.numeric(x), "\n")
  y <- as.POSIXct(c(4102444800, 5695963200, 13585233600), tz = tz)
  cat(format(y, "%Y-%m-%d %H:%M %Z"), as.POSIXlt(y)$isdst, "\n")
}

# strptime's literal `%`, an out-of-range `%z`, and a recycled format.
print(strptime("10%  5", "%d%%%m", tz = "UTC")$mday)
print(strptime("10 % 5", "%d %% %m", tz = "UTC")$mon)
print(strptime("10%5", "%d %% %m", tz = "UTC")$mon)
print(strptime("2020-01-01 +2500", "%Y-%m-%d %z", tz = "UTC"))
print(strptime("2020-01-01 +1260", "%Y-%m-%d %z", tz = "UTC"))
print(strptime(c("2020-01-02", "02/03/2020", "2020-01-04"), c("%Y-%m-%d", "%d/%m/%Y"), tz = "UTC"))
x <- as.POSIXct(c("2020-01-02 03:04:05", "2021-02-03 04:05:06", "2022-03-04 05:06:07"), tz = "UTC")
print(format(x, c("%Y", "%m")))
print(format(as.POSIXlt(x), c("%Y", "%m", "%d")))
print(format(as.Date(x), c("%Y", "%m")))

# A zero-length format, and names on a POSIXlt and on its year.
lt <- as.POSIXlt(c("2020-01-02 03:04:05", "2021-02-03", "2022-03-04"), tz = "UTC")
print(tryCatch(format(lt, character()), error = conditionMessage))
print(tryCatch(format(as.POSIXct(lt), character()), error = conditionMessage))
names(lt) <- 1:3
print(names(lt)); print(format(lt)); print(as.POSIXct(lt)); print(names(lt$year))
names(lt$year) <- c("a", "b", "c")
print(format(lt)); print(as.POSIXct(lt)); print(names(lt))
