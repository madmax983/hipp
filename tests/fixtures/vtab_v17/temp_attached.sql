-- Virtual tables in TEMP and attached databases (leaf `vtab_db`).
-- Cases end at a line `--`; a statement a line.
--
create virtual table temp.f using fts5(a,b)
insert into f values('one two','x'),('two three','y')
select rowid,* from f where f match 'two'
select name,type from sqlite_temp_schema
--
create virtual table temp.r using rtree(id,x0,x1)
insert into r values(1,2,3),(2,5,6)
select * from r where x0>3
select name,sql from sqlite_temp_schema
--
create virtual table temp.f using fts4(a,b)
insert into f values('one two','x'),('two three','y')
select rowid,* from f where f match 'two'
select name from sqlite_temp_schema
--
create virtual table temp.f using fts3(a)
insert into f values('one two')
select snippet(f) from f where f match 'two'
--
create virtual table f using fts5(a)
insert into f values('x y')
create virtual table temp.v using fts5vocab(main,f,'row')
select * from v
--
create virtual table f using fts4(a)
insert into f values('x y')
create virtual table temp.v using fts4aux(main,f)
select * from v
--
create virtual table temp.f using fts5(a)
insert into f values('x y')
create virtual table temp.v using fts5vocab(f,'row')
select * from v
--
create virtual table temp.d using dbstat
create table t(a)
select name,path from d
--
create virtual table temp.d using dbstat(main)
create table t(a)
select name,path from d
--
attach ':memory:' as x
create virtual table x.f using fts5(a)
insert into x.f values('one two')
select * from x.f where f match 'one'
select * from f('two')
select name from x.sqlite_schema
drop table x.f
select count(*) from x.sqlite_schema
--
attach ':memory:' as x
create virtual table x.r using rtree(id,a,b)
insert into x.r values(1,2,3)
select * from x.r
update r set a=1
delete from r
select count(*) from x.r_node
--
attach ':memory:' as x
create virtual table x.f using fts4(a)
insert into x.f values('one two')
select *,offsets(f) from f where f match 'one'
--
create virtual table temp.s using generate_series
select * from s limit 2
--
create virtual table temp.f using fts5(a)
insert into f values('a b')
create table m(a)
insert into m values(1)
select m.a,f.a from m,f where f match 'b'
select m.a,f.a from m join temp.f on f.rowid=m.rowid
insert into m select a from f
select * from m
--
attach ':memory:' as x
create virtual table x.f using fts5(a)
insert into f values('a b')
create table m(a)
insert into m values(1)
select m.a,f.a,rank<0,bm25(f)<0 from m,f where f match 'b'
insert into m select a from x.f
select * from m
insert into f select a||' z' from m
select highlight(f,0,'[',']') from f where f match 'z'
delete from f where a in (select a from m)
select count(*) from f
--
create virtual table f using fts5(a)
insert into f values('a b')
create temp table m(a)
insert into m values('a')
select f.a from f,m where f match m.a
insert into f select a||'q' from m
select * from f
insert into m select a from f where f match 'b'
select * from m
--
create virtual table f using fts5(a)
attach ':memory:' as x
create table x.m(a)
insert into x.m values('p q')
insert into f select a from m
select f.a,m.a from f,x.m where f match 'q'
insert into m select a from f where f match 'p'
select * from m
--
create virtual table temp.f using fts5(a)
alter table f rename to g
insert into g values('x')
select * from g
select name from sqlite_temp_schema
drop table g
select count(*) from sqlite_temp_schema
--
create virtual table temp.r using rtree(id,x0,x1)
explain query plan select * from r where x0>3
--
create virtual table temp.f using fts5(a)
begin
insert into f values('q')
savepoint s
insert into f values('q r')
rollback to s
select count(*) from f('q')
rollback
select count(*) from f('q')
--
create virtual table temp.f using fts5(a)
pragma table_info(f)
pragma table_list(f)
pragma integrity_check
insert into f(f) values('integrity-check')
insert into f(f) values('optimize')
drop table f
--
create virtual table if not exists temp.f using fts5(a)
create virtual table if not exists temp.f using fts5(a)
create virtual table temp.f using fts5(a)
--
create virtual table temp.f using nosuch(a)
--
attach ':memory:' as x
create virtual table x.f using nosuch(a)
--
create virtual table nodb.f using fts5(a)
--
select * from main.generate_series(1,2)
select * from temp.generate_series(1,2)
--
attach ':memory:' as x
select value from x.generate_series(1,2)
select count(*) from x.dbstat
select name from temp.dbstat
--
create virtual table v using fts5vocab(main,f,row)
--
create virtual table temp.v using fts5vocab(nodb,f,row)
select * from v
--
create virtual table temp.v using fts5vocab(f,row)
select * from v
--
create virtual table temp.v using fts5vocab(temp,f,row)
select * from v
--
attach ':memory:' as x
create virtual table x.v using fts5vocab(main,f,row)
--
attach ':memory:' as x
create virtual table x.v using fts5vocab(f,row)
create virtual table f using fts5(a)
insert into f values('m')
select * from v
create virtual table x.f using fts5(a)
insert into x.f values('q')
select * from v
--
create virtual table v using fts4aux(main,f)
--
create virtual table temp.v using fts4aux(nodb,f)
--
create virtual table temp.v using fts4aux(temp,f)
select * from v
--
attach ':memory:' as x
create virtual table x.d using dbstat
create table t(a)
create table x.u(b)
select name from x.d
create virtual table x.e using dbstat(x)
select name from x.e
--
create virtual table temp.d using dbstat(temp)
select name from d
create temp table z(a)
select name from d
select name from d join z on 1
--
create virtual table temp.d using dbstat(nodb)
--
create temp table t(a)
create virtual table temp.t_node using rtree(a,b,c)
create virtual table temp.t using rtree(a,b,c)
--
create virtual table temp.r using rtree(a,b,c)
insert into r values(1,2,3)
select rtreecheck('temp','r'), rtreecheck('r')
--
create virtual table temp.f using fts5(a)
create virtual table f using fts5(a)
insert into f values('t')
insert into main.f values('m')
select * from f
select * from main.f
select * from temp.f, main.f
select temp.f.a, main.f.a from temp.f, main.f
--
create virtual table temp.f using fts4(a)
create virtual table f using fts4(a)
insert into f values('t x')
insert into main.f values('m x')
select offsets(f) from temp.f as f, main.f as g where f match 'x'
select snippet(g) from temp.f as f, main.f as g where g match 'x'
--
attach ':memory:' as x
create table x.t(a,b)
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3),(2,4,5)
insert into t values(1,0),(2,0)
update t set b=(select x1 from r where id=t.a)
select * from t
delete from t where a in (select id from r where x0>3)
select * from t
insert into t select id,x0 from r returning a
select * from t
--
attach ':memory:' as x
create virtual table f using fts5(a)
insert into f values('p q'),('q r')
create table x.t as select rowid as i,a from f
select * from t
create table x.u(a primary key, n default 1)
insert into u(a) select a from f where f match 'q' on conflict do nothing
with c as (select a from f) insert into x.u(a) select a from c where true on conflict(a) do update set n=n+1 returning *
--
create virtual table f using fts5(a)
insert into f values('p q'),('q r')
create temp table u(a primary key, n default 1)
insert into u(a) select a from f where f match 'q'
with c as (select a from f) insert into u(a) select a from c where true on conflict(a) do update set n=n+1 returning *
create temp table z as select highlight(f,0,'<','>') h from f where f match 'q'
select * from z
--
create virtual table temp.f using fts5(a)
create table t(a)
insert into t values('m n'),('n o')
insert into f select a from t
insert into f(rowid,a) select rowid+10,a from t
select rowid,* from f('n')
replace into f(rowid,a) select 11,'zz' from t
select rowid,* from f
insert or replace into temp.f(rowid,a) select 12,'yy' from t limit 1
select rowid,* from f
--
create virtual table temp.f using fts5(a)
create table t(a)
insert into t values('m n')
create temp view v as select a from f where f match 'n'
insert into f select a from t
select * from v
insert into t select a from v
select * from t
select count(*) from v,t
--
create virtual table f using fts5(a)
create temp view v as select a from f where f match 'n'
insert into f values('n m')
select * from v
--
create virtual table temp.f using fts5(a)
create table t(a)
create temp trigger tr after insert on t begin insert into f values(new.a); end
insert into t values('q w'),('e')
select * from f
begin
insert into t values('zz')
rollback
select count(*) from f
--
attach ':memory:' as x
create table x.t(a)
create virtual table x.f using fts5(a, content='t')
create trigger x.tr after insert on t begin insert into f(rowid,a) values(new.rowid,new.a); end
insert into t values('hello world')
select rowid,* from x.f('hello')
insert into f(f) values('rebuild')
insert into f(f) values('integrity-check')
select * from f where rowid=1
--
attach ':memory:' as x
begin
create virtual table x.f using fts5(a)
insert into f values('a')
savepoint s
insert into f values('b')
rollback to s
commit
select * from f
select name from x.sqlite_schema
detach x
--
attach ':memory:' as x
create virtual table x.f using fts5(a)
insert into f values('a')
begin
select m.*,f.* from f, (select 1) m
detach x
--
create virtual table temp.f using fts5(a)
insert into f values('a b'),('b c')
create table t(q)
insert into t values('a'),('b'),('c')
select q,(select count(*) from f where f match t.q) from t
select q, a from t left join f on f match q
select q,a from t,f(q)
select * from t where exists(select 1 from f where f match q and rowid=2)
--
create virtual table temp.f using fts5(a)
insert into f values('a b'),('b c')
create table t(q)
insert into t values(2),(1)
select a from f where rowid in (select q from t)
select a from t,f where f.rowid=t.q
select a from f where f match 'a' or f match 'c'
select t.q,a from t,f where f match 'a' or f match 'c'
--
create virtual table temp.r using rtree(id,a,b)
insert into r values(1,1,2),(2,3,4)
create table t(i)
insert into t values(2),(3),(1)
select t.i,r.a from t left join r on r.id=t.i
select t.i,r.id from t,r where r.a<=t.i and r.b>=t.i
select max(r.b) from t,r
select id from r order by a desc
select r.id from t join r on 1 order by 1 limit 2
--
attach ':memory:' as x
create virtual table x.r using rtree(id,a,b)
insert into r values(1,1,2),(2,3,4)
select r.id,q.id from x.r as r, x.r as q
create table t(i)
insert into t values(2)
select t.i,x.r.a from t,x.r where x.r.id=t.i
explain query plan select t.i,x.r.a from t,x.r where x.r.id=t.i
--
create virtual table temp.f using fts5(a)
explain query plan select * from f where f match 'x'
create table t(a)
explain query plan select * from t,f where f match t.a
--
create virtual table temp.f using fts5(a)
drop table temp.f
select count(*) from sqlite_temp_schema
create virtual table temp.f using fts4(a)
drop table f
select count(*) from sqlite_temp_schema
create virtual table temp.f using rtree(a,b,c)
drop table f
select count(*) from sqlite_temp_schema
--
create virtual table temp.f using fts5(a)
insert into f values('x')
alter table temp.f rename to g
select * from g
select sql from temp.sqlite_schema
--
create virtual table f using fts5(a)
insert into f values('x y')
create virtual table temp.v using fts5vocab(main,f,'instance')
create temp table k(a)
insert into k select term from v
select * from k
insert into k select 'z'||term from v where doc=1
select count(*) from k
create temp table kk as select * from v
select * from kk
drop table v
select name from sqlite_temp_schema
--
create virtual table temp.x using fts3tokenize
select token from x where input='a b'
create temp table t(a)
insert into t select token from x where input='c d'
select * from t
--
pragma table_list(sqlite_schema)
create temp table t(a)
pragma table_list(t)
pragma table_list
--
create virtual table temp.f using fts5(a)
insert into f values('b')
select f.*, sqlite_schema.name from f, sqlite_schema
select temp.f.a from temp.f
select f.a,f.rowid,f.rank from temp.f f
select * from (select a from temp.f)
with c as (select * from f) select * from c
select a from f union select 1
--
create virtual table temp.f using fts5(a)
create index temp.i on f(a)
--
create virtual table temp.f using fts5(a)
create temp trigger z after insert on f begin select 1; end
--
attach ':memory:' as x
create virtual table x.f using fts4(a,b)
insert into f(rowid,a,b) values(7,'x','y')
update f set a='q w' where rowid=7
select docid,*,hex(matchinfo(f)) from f where f match 'w'
delete from x.f where docid=7
select * from x.f_segdir
