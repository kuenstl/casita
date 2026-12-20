# Fixtures

Real answers of GeoSphere Austria's nowcast, recorded on 2026-12-20 with

    GET https://dataset.api.hub.geosphere.at/v1/timeseries/forecast/nowcast-v1-15min-1km?parameters=rr&lat_lon=<lat>,<lon>&output_format=geojson

for two public points (city centres), reformatted with indentation only:

- `nowcast_dry.json`: Vienna, 48.2082,16.3738, no rain.
- `nowcast_rain.json`: Klagenfurt, 46.62,14.31, rain throughout.

A point outside the area is answered with HTTP 400 and
`{"detail":"Requested point 40.0,16.37 is outside of dataset bounds!"}`.
