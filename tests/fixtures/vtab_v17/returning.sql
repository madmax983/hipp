-- RETURNING subqueries that read the written table.
-- Cases end at a line `--`; a statement a line.
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3),(2,3,4) returning id,(select count(*) from r),(select max(id) from r),(select count(*) from r_rowid)
--
create virtual table r using fts5(a)
insert into r values(1),(2) returning a,(select count(*) from r),(select max(rowid) from r)
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3),(2,3,4) returning id,(select count(*) from r)
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3),(2,3,4) returning id,(select count(id) from r where id>0)
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3),(2,3,4) returning id,(select max(id) from r)
--
create virtual table r using fts4(a)
insert into r values(1),(2) returning a,(select count(*) from r),(select max(docid) from r), exists(select 1 from r where r match '1')
--
create virtual table r using fts5(a)
create table t(a)
insert into r values(1),(2) returning a,(select count(*) from r),(select max(rowid) from t), exists(select 1 from r where r match '1')
--
create virtual table r using fts4(a,b)
begin
insert into r values('x','y')
insert into r values('x a',2),('x b',3),('x c',4) returning (select count(*) from r where r match 'x'),(select group_concat(docid) from r where r match 'x'),docid,rowid,a
insert into r values('k','x')
commit
select docid,* from r where r match 'x'
select level,idx,hex(root) from r_segdir
--
create virtual table r using fts5(a,b,prefix=2)
begin
insert into r values('x','y')
insert into r values('x a',2),('x b',3),('x c',4) returning (select count(*) from r where r match 'x'),(select group_concat(rowid) from r where r match 'x'),rowid,a
insert into r values('k','x')
commit
select rowid,* from r where r match 'x'
select id,hex(block) from r_data
--
create virtual table r using fts5(a,b,prefix=2)
insert into r values('x a',2),('x b',3),('x c',4) returning (select count(*) from r where r match 'x'),(select max(rowid) from r where r match 'x'),rowid,a,rank,r
select id,hex(block) from r_data
