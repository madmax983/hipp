-- R*Tree RETURNING and UPDATE FROM, renames (leaf `vtab_alter`).
-- Cases end at a line `--`; a statement a line.
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3) returning *
insert into r values(2,2,3) returning id,x0
update r set x1=9 returning *
delete from r returning *
--
create virtual table r using rtree(id,x0,x1,+c)
insert into r values(1,2,3,'q') returning *,rowid
update r set c='z' returning c
insert into r(x0,x1) values(4,5) returning id
--
create virtual table r using rtree(id,x0,x1)
create table t(i,v)
insert into t values(1,1),(2,3)
insert into r values(1,2,3),(2,4,5),(3,6,7)
update r set x0=t.v from t where t.i=r.id
select * from r
--
create virtual table r using rtree(id,x0,x1)
create view v as select * from r
alter table r rename to q
select sql from sqlite_schema
--
create virtual table r using rtree(id,x0,x1)
create table t(a)
create view v as select a from t
alter table r rename to q
select sql from sqlite_schema
--
create virtual table f using fts5(a)
create table t(a)
create trigger tr after insert on t begin insert into f values(new.a); end
alter table f rename to g
select sql from sqlite_schema
insert into t values('x')
select * from g
--
create virtual table r using rtree(id,x0,x1)
create table t(a)
create trigger tr after insert on t begin insert into r values(new.a,1,2); end
alter table r rename to g
select sql from sqlite_schema
insert into t values(4)
select * from g
--
create virtual table f using fts4(a)
create table t(a)
create trigger tr after insert on t begin insert into f values(new.a); end
create view w as select * from f
alter table f rename to g
select sql from sqlite_schema
insert into t values('x')
select * from g
--
create virtual table f using fts5(a, locale=1)
insert into f values('one two')
insert into f values(fts5_locale('en','three four'))
select a, typeof(a), fts5_get_locale(f,0) from f
select * from f('three')
select hex(c0),l0 from f_content
select * from f_config
--
create virtual table f using fts5(a, tokendata=1)
insert into f values('one two')
select * from f('one')
select * from f_config
select hex(block) from f_data
--
create virtual table f using fts5(a, b unindexed, content='', contentless_unindexed=1)
insert into f values('one two','z')
select *,rowid from f
select sql from sqlite_schema
select * from f_content
--
create virtual table f using fts5(a, b unindexed, content='', contentless_unindexed=1, contentless_delete=1)
insert into f values('one two','z')
insert into f values('q','w')
update f set b='n' where rowid=2
delete from f where rowid=1
select *,rowid from f
--
create virtual table f using fts5(a)
insert into f(f,rank) values('insttoken',1)
insert into f values('one two onex')
select highlight(f,0,'[',']') from f('on*')
select * from f_config
select fts5_insttoken('x')
--
create virtual table f using fts5(a)
insert into f values('one two onex')
select rowid from f where f match fts5_insttoken('on*')
--
select fts5_get_locale('a',1)
--
create virtual table f using fts5(a)
insert into f values(fts5_locale('en','x'))
--
create virtual table f using fts5(a, locale=2)
--
create virtual table f using fts5(a, tokendata=2)
--
create virtual table f using fts5(a, contentless_unindexed=2)
--
create virtual table f using fts5(a, contentless_unindexed=1)
--
create virtual table f using fts5(a, content='', contentless_delete=1, contentless_unindexed=1)
insert into f values('x')
select sql from sqlite_schema
--
create virtual table f using fts5(a)
insert into f values('x y')
delete from f_data where id>10
pragma integrity_check
insert into f(f) values('integrity-check')
--
create virtual table f using fts5(a)
insert into f values('x y')
pragma integrity_check
update f_content set c0='z z'
pragma integrity_check
pragma quick_check
pragma integrity_check(f)
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3),(2,3,4)
pragma integrity_check
delete from r_rowid where rowid=1
pragma integrity_check
select rtreecheck('r')
select rtreecheck('main','r')
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3)
update r_node set data=x'00'
pragma integrity_check
select rtreecheck('r')
--
create virtual table f using fts4(a)
insert into f values('x y')
pragma integrity_check
update f_content set c0a='z'
pragma integrity_check
pragma quick_check
--
create virtual table f using fts4(a)
insert into f values('a'),('b')
begin
insert into f values('c')
create temp table z(a)
select hex(root) from f_segdir
rollback
--
create virtual table r using rtree(id,x0,x1,+c text)
insert into r(rowid,x0,x1) values(7,2,3) returning *,rowid,typeof(id)
insert into r values('5','2','3',4) returning *,typeof(id),typeof(x0),typeof(c),rowid,oid
select * from r
--
create virtual table r using rtree_i32(id,x0,x1)
insert into r values(null,2.7,3) returning *,typeof(x0),id,rowid
insert into r values(1,2,3),(4,5,6) returning id+1
select * from r
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3)
insert into r values(1,2,3) returning id
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3)
insert or ignore into r values(1,2,3),(2,3,4) returning id
insert or replace into r values(1,8,9) returning id, x0
select * from r
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,5,3) returning id
--
create virtual table r using rtree(id,x0,x1)
insert or ignore into r values(1,5,3),(2,3,4) returning id
--
create virtual table r using rtree(id,x0,x1)
insert into r select 1,2,3 union all select 2,3,4 returning id, (select count(*) from r)
select changes(), last_insert_rowid()
--
create virtual table r using rtree(id,x0,x1)
insert into r values(1,2,3) returning r.id, zz
--
create virtual table r using rtree(id,x0,x1,+n)
create table t(i,v)
insert into t values(1,1),(2,3),(1,2)
insert into r values(1,2,3,'a'),(2,4,5,'b'),(3,6,7,'c')
update r set x0=t.v,n=n||t.v from t where t.i=r.id
select * from r order by id
select changes()
--
create virtual table r using rtree(id,x0,x1)
create table t(i,v)
insert into t values(1,1),(2,3)
insert into r values(1,2,3),(2,4,5),(3,6,7)
update r as q set id=id+10 from t where t.i=q.id and q.x0>3
select * from r order by id
--
create virtual table r using rtree(id,x0,x1)
create table t(i,v)
insert into t values(1,1),(2,3)
insert into r values(1,2,3),(2,4,5),(3,6,7)
update r set x1=t.v+20 from t
select * from r
update r set x1=t.v+20 from t, t as u where r.id=u.i
select * from r
--
create virtual table r using rtree(id,x0,x1)
create table t(i,v)
insert into t values(1,1)
insert into r values(1,2,3)
update r set id=null from t
select * from r
--
create virtual table r using rtree(id,x0,x1)
create view v as select r.id, q.x0 from r, r as q
create view w as with r as (select 1 a) select * from r
alter table r rename to z
select sql from sqlite_schema
select count(*) from v
--
create virtual table r using rtree(id,x0,x1)
create table t(a references r(id), b)
alter table r rename to "z q"
select sql from sqlite_schema
insert into "z q" values(1,2,3)
select * from "z q"
--
create virtual table f using fts5(a,b)
create table t(a)
create trigger tr after insert on t begin insert into f(a,b) select new.a, f.b from f where f match 'x'; update f set a=new.a where f.rowid=1; delete from f where rowid=2; end
insert into f values('x','y')
alter table f rename to g
select sql from sqlite_schema where type='trigger'
insert into t values('zz')
select rowid,* from g
--
create virtual table f using fts5(a,b)
create view v as select highlight(f,0,'[',']') h, rank from f where f match 'x' order by rank
insert into f values('x','y')
alter table f rename to g
select sql from sqlite_schema where type='view'
--
create virtual table f using fts5(a,b)
create view v as select nosuch from f
alter table f rename to g
--
create virtual table f using fts5(a,b)
begin
insert into f values('p','q')
create view v as select a from f
alter table f rename to g
select * from v
rollback
select sql from sqlite_schema where name in('f','v')
--
create table t(a)
create virtual table f using fts5(a, content=t)
create view v as select * from t
insert into t values('q')
insert into f(f) values('rebuild')
alter table t rename to u
select sql from sqlite_schema where type='table' and name in ('f','u')
select * from f
--
create virtual table s using dbstat
alter table s rename to y
--
create virtual table f using fts5(a)
create virtual table v using fts5vocab(f,row)
alter table v rename to w
select sql from sqlite_schema where name in('v','w')
--
create virtual table f using fts5(a)
alter table f add column b
--
create virtual table f using fts5(a)
alter table f rename column a to b
--
create virtual table f using fts5(a)
alter table f drop column a
--
create virtual table z using dbstat
create virtual table b using fts4
create table t(a)
create table u(b references t(a))
alter table t rename to g
alter table g rename a to k
alter table g add x
alter table g drop x
select sql from sqlite_schema
--
create virtual table z using dbstat
create virtual table b using fts4
create virtual table f using fts5(a)
create table u(b references f(a))
alter table f rename to g
select sql from sqlite_schema
