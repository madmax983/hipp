-- ALTER TABLE beside TEMP views and triggers that read virtual tables.
-- Cases end at a line `--`; a statement a line.
--
create virtual table f using fts5(a,b)
create temp view v as select a from f
alter table f rename to g
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create temp view v as select a, rank from f where f match 'x'
alter table f rename to g
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create table t(x,y)
create temp view v as select highlight(f,0,'<','>'),x from f, t where f match 'x' and t.x=f.rowid
alter table t rename to g
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create table t(x,y)
create temp view v as select highlight(f,0,'<','>'),x from f, t where f match 'x' and t.x=f.rowid
alter table t rename column x to z
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create table t(x,y)
create temp view v as select x from f('hi'), t where t.x=f.rowid
alter table t rename column x to z
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create temp view v as select x.a from f('hi') x join main.f_data d
alter table f rename to g
select sql from sqlite_temp_schema
--
create virtual table r using rtree(id,x0,x1)
create temp view v as select r.id, x0 from r where x0>1
create temp view w as select id from v
alter table r rename to s
select sql from sqlite_temp_schema
--
create virtual table r using rtree(id,x0,x1)
create table t(a)
create temp trigger tr after insert on t begin insert into r values(new.a,1,2); update r set x1=9 where id=new.a; delete from r where id=3; end
alter table r rename to s
insert into t values(1)
select * from s
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create temp table t(x)
create temp trigger tr after insert on t begin insert into f(a) values(new.x); end
alter table f rename to g
insert into t values('x')
select * from g
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create temp view v as select nosuch from f
create table t(a)
alter table t rename to u
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create temp view v as select nosuch from f
alter table f rename to u
select sql from sqlite_temp_schema
--
create virtual table temp.f using fts5(a,b)
create temp view v as select a from f
alter table f rename to u
select sql from sqlite_temp_schema where type='view'
--
create virtual table temp.f using fts4(a,b)
create temp view v as select a, snippet(f) from f where a match 'q'
alter table f rename to u
select sql from sqlite_temp_schema where type='view'
--
create virtual table temp.f using fts4(a,b)
create temp view v as select a from f where a match 'q'
alter table f rename to u
select sql from sqlite_temp_schema where type='view'
--
attach ':memory:' as x
create virtual table x.f using fts4(a,b)
create temp view v as select a from f where a match 'q'
create temp view w as select a from x.f
alter table x.f rename to u
select sql from sqlite_temp_schema where type='view'
select count(*) from v
--
attach ':memory:' as x
create virtual table x.f using fts4(a,b)
create virtual table f using fts5(z)
create temp view v as select z from f
create temp view w as select a from x.f
alter table x.f rename to u
select sql from sqlite_temp_schema where type='view'
select count(*) from v
--
pragma legacy_alter_table=on
create virtual table f using fts5(a,b)
create temp view v as select a from f
create view v2 as select a from f
alter table f rename to g
select sql from sqlite_temp_schema
select sql from sqlite_schema where type='view'
--
pragma legacy_alter_table=on
create virtual table f using fts5(a,b)
create temp table t(a)
create temp trigger tr after insert on t begin insert into f(a) values(new.a); end
alter table f rename to g
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create virtual table w using fts5vocab(f,row)
create temp view v as select term,doc from w
alter table w rename to q
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create table t(x)
create temp view v as select * from f, t
alter table t add column y
alter table t rename column y to z
alter table t drop column z
select sql from sqlite_temp_schema
--
create table t(x)
create temp view v as select value from generate_series(1,3), t
create temp view d as select name from dbstat, t
alter table t rename to u
select sql from sqlite_temp_schema
--
begin
create virtual table f using fts5(a,b)
insert into f values('p','q')
create temp view v as select a from f
alter table f rename to g
select * from v
rollback
select count(*) from sqlite_temp_schema
--
create virtual table temp.f using fts5(a,b)
create temp table t(a)
create temp trigger tr after insert on t begin insert into f(a) values(new.a); end
alter table f rename to g
select sql from sqlite_temp_schema where type='trigger'
insert into t values('x')
select * from g
--
create virtual table f using fts5(a,b)
create temp view v as select a from main.f
create temp trigger tr instead of insert on v begin insert into f(a) values(new.a); end
alter table f rename to g
select sql from sqlite_temp_schema
insert into v values('x')
select * from g
--
create virtual table f using fts5(a,b)
create temp view f as select 1 a
create temp view v as select a from f
create temp view w as select a from main.f
alter table main.f rename to g
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create temp view v as select a from f('hi')
alter table f rename to g
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create temp view v as select x.a from f('hi') x
alter table f rename to g
select sql from sqlite_temp_schema
--
create virtual table f using fts5(a,b)
create view v as select a from f('hi')
alter table f rename to g
select sql from sqlite_schema where type='view'
--
create table t(a,b)
create virtual table f using fts4(content=t)
create temp view v as select a, b from f
alter table f rename to g
select sql from sqlite_temp_schema
--
create table t(a)
create virtual table f using fts5(a)
create temp view v as select f.a, f.rowid, f.rank from f, t
alter table t rename to g
select sql from sqlite_temp_schema
--
create table t(a)
create temp view v as select name from pragma_table_info('t')
create temp trigger r after insert on t begin select count(*) from dbstat; end
alter table t rename to g
select sql from sqlite_temp_schema
--
create table t(a)
create virtual table f using fts5(a)
create temp trigger r after insert on t begin insert into f(f) values('optimize'); insert into f(f,rank) values('merge',4); delete from f where f match 'q'; end
alter table t rename to g
insert into g values(1)
select sql from sqlite_temp_schema
--
create table t(a)
create virtual table f using fts5(a)
create temp trigger r after insert on t begin insert into f(f) values('optimize'); end
alter table f rename to g
select sql from sqlite_temp_schema
