import os
import duckdb,time,collections,json
S=os.environ['OG_EXPERIMENT_DATA'].rstrip('/')+'/poiss/'
c=duckdb.connect(); t=time.time()
c.execute(f"INSTALL httpfs; LOAD httpfs; SET s3_region='us-west-2'; SET threads=3; SET memory_limit='3GB'; SET temp_directory='{S}tmp'")
print(c.execute(f"SELECT typeof(relevant_candidates), relevant_candidates, user_geolocation FROM '{S}train.parquet' LIMIT 1").fetchall())
print(c.execute(f"SELECT query_country,count(*) n FROM '{S}train.parquet' GROUP BY 1 ORDER BY 2 DESC LIMIT 14").fetchall())
c.execute(f"""CREATE TABLE q AS SELECT *, CASE WHEN user_geolocation.lng BETWEEN -77.12 AND -76.90 AND user_geolocation.lat BETWEEN 38.79 AND 39.0 THEN 'dc'
 WHEN query_country='NL' THEN 'nl' WHEN query_country='LU' THEN 'lu' END AS box FROM read_parquet(['{S}train.parquet','{S}test.parquet'],union_by_name=true)""")
print(c.execute("SELECT box,split,intent_group,count(*) FROM q WHERE box IS NOT NULL GROUP BY ALL ORDER BY ALL").fetchall())
c.execute(f"CREATE TABLE w AS SELECT DISTINCT box, unnest(relevant_candidates) AS asked FROM q WHERE box IS NOT NULL")
c.execute(f"CREATE TABLE want AS SELECT w.box, w.asked, coalesce(i.new_id,w.asked) AS id FROM w LEFT JOIN '{S}idmap.parquet' i ON i.old_id=w.asked")
print('wanted',c.execute('SELECT box,count(*) FROM want GROUP BY 1').fetchall())
src="s3://overturemaps-us-west-2/release/2026-11-18.0/theme=places/type=place/*.parquet"
c.execute(f"""COPY (SELECT want.box,want.asked,p.names.primary AS name,(p.bbox.xmin+p.bbox.xmax)/2 AS lon,(p.bbox.ymin+p.bbox.ymax)/2 AS lat,p.taxonomy.primary AS kind,p.confidence FROM read_parquet('{src}') p JOIN want ON p.id=want.id
 WHERE (p.bbox.xmin BETWEEN -78.2 AND -76.0 AND p.bbox.ymin BETWEEN 38.2 AND 39.8) OR (p.bbox.xmin BETWEEN 3.0 AND 7.6 AND p.bbox.ymin BETWEEN 49.3 AND 53.8)) TO '{S}geo/places.parquet' (FORMAT parquet)""")
c.execute(f"COPY (SELECT box,split,query_id,query_text,user_geolocation.lng AS lon,user_geolocation.lat AS lat,language,intent_group,relevant_candidates AS answers FROM q WHERE box IS NOT NULL) TO '{S}geo/asked.parquet' (FORMAT parquet)")
print(c.execute(f"SELECT box,count(*) FROM '{S}geo/places.parquet' GROUP BY 1").fetchall(), round(time.time()-t))
